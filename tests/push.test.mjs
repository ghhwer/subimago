// From a project to an app: the real `subimago push`, the real server, and the SDK. What the kernel would be is a few bytes here, so
// nothing boots. Needs `cargo build -p subimago-cli -p subimago-server`.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { Remote } from '../sdk/index.js';
import { contents } from '../sdk/remote.js';
import { sha, startServer } from './start-server.mjs';

const CLI = new URL('../target/debug/subimago', import.meta.url).pathname;
const { SUBIMAGO_STATE, ...inherited } = process.env;
let server, home, dir;
/** Resolves with { status, out, err }. */
const run = (args, env = {}) => new Promise((resolve) => execFile(CLI, args, { cwd: dir, env: { ...inherited, HOME: home, XDG_CONFIG_HOME: '', SUBIMAGO_PUSH_TOKEN: server.token, ...env } },
  (e, out, err) => resolve({ status: e?.code ?? 0, out: out.trim(), err: err.trim() })));
const good = async (...args) => { const r = await run(args); assert.equal(r.status, 0, r.err); return r; };
const refused = async (why, args, env) => { const r = await run(args, env); assert.equal(r.status, 2, r.out); assert.match(r.err, why); return r; };
const project = (version, release = 'layer = "alpine"\ndata = ["/srv", "/home"]', name = 'acme/python') => writeFileSync(`${dir}/subimago.toml`, `remote = "${server.url}"\n[project]\nname = "${name}"\nversion = "${version}"\nstate = "state"\n[release]\n${release}\n`);

before(async () => {
  assert.ok(existsSync(CLI), 'needs `cargo build -p subimago-cli`');
  server = await startServer();
  assert.ok(server, 'needs `cargo build -p subimago-server`');
  home = mkdtempSync(`${tmpdir()}/subimago-push-`);
  dir = `${home}/project`;
  mkdirSync(`${dir}/state/store/names`, { recursive: true });
  mkdirSync(`${home}/files/etc`, { recursive: true });
  for (const f of ['Image', 'initramfs-9p.cpio.gz']) writeFileSync(`${dir}/state/${f}`, `this is ${f}`);
  writeFileSync(`${home}/files/etc/conf`, 'key={{subimago:API_KEY}}\n');
  writeFileSync(`${home}/files/large`, Buffer.alloc(9 << 20, 'x')); // more than one request takes
  project('0.1.0');
  const { out } = await good('layer', 'build', `${home}/files`, '--state', 'state', '--template', 'etc/conf');
  for (const n of ['alpine', 'hello']) writeFileSync(`${dir}/state/store/names/${n}.digest`, `${out}\n`);
});
after(async () => { await server?.stop(); if (home) rmSync(home, { recursive: true }); });

test('what a project pushes is what an app gets, and layers that were not released stay', async () => {
  mkdirSync(`${home}/mine`);
  writeFileSync(`${home}/mine/secret`, 'not released');
  const { out: mine } = await good('layer', 'build', `${home}/mine`);
  const first = await good('push');
  assert.match(first.out, /^pushed acme\/python@0\.1\.0 to http:.* sent$/);
  assert.match((await good('push')).out, /already, just as it is here/);

  const release = await new Remote(server.url).release('acme/python');
  assert.deepEqual({ ...release }, { name: 'acme/python', version: '0.1.0', secrets: ['API_KEY'], data: ['/home', '/srv'], server: `${server.url}/` });
  const got = await contents(release), text = (b) => new TextDecoder().decode(b);
  assert.deepEqual([got.kernel, got.initramfs, ...got.templates].map(text), ['this is Image', 'this is initramfs-9p.cpio.gz', 'key={{subimago:API_KEY}}\n']);
  assert.deepEqual([got.secrets, got.layers.length], [['API_KEY'], 1]);
  for (const c of got.chunks) assert.equal(Number((await fetch(`${server.url}/blob/${c.digest}`)).headers.get('content-length')), c.len);
  for (const d of [mine, sha('not released')]) assert.equal((await fetch(`${server.url}/blob/${d}`)).status, 404);
});

test('unfinished work goes to @dev, and only who asks for it gets it', async () => {
  const remote = new Remote(server.url), kernel = async (which) => new TextDecoder().decode((await contents(await remote.release(which))).kernel);
  await good('push', '--dev');
  writeFileSync(`${dir}/state/Image`, 'a newer kernel');
  assert.match((await good('push', '--dev')).out, /only if it asks for @dev/);
  assert.deepEqual([await kernel('acme/python@dev'), await kernel('acme/python')], ['a newer kernel', 'this is Image']);
  await refused(/never changes: raise `version`/, ['push']);
  project('0.2.0');
  const { err } = await good('push');
  assert.match(err, /acme\/python@0\.2\.0 to http/);
  assert.equal(await kernel('acme/python'), 'a newer kernel');
  project('0.1.9');
  await refused(/at 0\.2\.0 already/, ['push']);
  project('0.3.0', 'layer = "alpine"');
  await refused(/`data` was \/home, \/srv in 0\.2\.0 and is none now/, ['push']);
  project('0.2.0');
});

test('a project with several releases pushes all of them, or those that are named', async () => {
  const several = (tools) => project('0.5.0', `layer = "alpine"\n[releases."acme/one"]\nlayer = "alpine"\n[releases."acme/tools"]\nlayer = "hello"\nversion = "${tools}"\ndata = ["/home"]`, 'acme/several');
  const remote = new Remote(server.url), version = async (name) => (await remote.release(name)).version;
  several('2.0.0');
  assert.match((await good('push', 'acme/tools')).out, /^pushed acme\/tools@2\.0\.0 to \S+, .* sent$/);
  await assert.rejects(remote.release('acme/one'));
  const { out } = await good('push');
  assert.match(out, /^pushed acme\/several@0\.5\.0 .*\npushed acme\/one@0\.5\.0 .*\nacme\/tools@2\.0\.0 is at .* already/);
  assert.deepEqual([await version('acme/several'), await version('acme/one'), await version('acme/tools')], ['0.5.0', '0.5.0', '2.0.0']);
  assert.deepEqual([(await remote.release('acme/tools')).data, (await remote.release('acme/one')).data], [['/home'], []]);
  assert.equal((await good('push', '--dev')).out.split('\n').length, 3);

  // One that the server refuses does not keep the others back, but the command fails.
  several('1.0.0');
  writeFileSync(`${dir}/subimago.toml`, readFileSync(`${dir}/subimago.toml`, 'utf8').replace('0.5.0', '0.6.0'));
  const r = await refused(/acme\/tools: .*at 2\.0\.0 already[^]*1 of 3 releases not pushed: acme\/tools/, ['push']);
  assert.match(r.out, /several@0\.6\.0[^]*one@0\.6\.0/);
  // A mistake in one is found before any is sent.
  project('0.7.0', 'layer = "alpine"\n[releases."acme/tools"]\nversion = "3.0.0"', 'acme/several');
  await refused(/`layer` in \[releases\."acme\/tools"\]/, ['push']);
  assert.equal(await version('acme/several'), '0.6.0');
  await refused(/no release "acme\/other": there are acme\/several, acme\/tools/, ['push', 'acme/other']);
  project('0.2.0');
});

test('what is missing for a push is said before anything is sent', async () => {
  const { err } = await refused(/refused the token in SUBIMAGO_PUSH_TOKEN/, ['push'], { SUBIMAGO_PUSH_TOKEN: 'wrong' });
  assert.doesNotMatch(err, /sending/);
  await refused(/needs the token of http.*SUBIMAGO_PUSH_TOKEN.*subimago-server init/, ['push'], { SUBIMAGO_PUSH_TOKEN: '' });
  await refused(/not a token/, ['push'], { SUBIMAGO_PUSH_TOKEN: 'a"\nurl = "http://x' });
  await refused(/cannot reach http:\/\/127\.0\.0\.1:1/, ['push', '--remote', 'http://127.0.0.1:1']);
  await refused(/is it the address of a subimago-server/, ['push', '--remote', `${server.url}/blob`]);
  await refused(/not the address of a server/, ['push', '--remote', '/srv/releases']);
  await refused(/layers stay in the project/, ['layer', 'push']);
  project('0.3.0', '');
  await refused(/`layer` in \[release\]/, ['push']);
  project('0.3.0', undefined, 'python');
  await refused(/such as acme\/python/, ['push']);
  project('0.3.0', 'layer = "tools"\n[layers]\ntools = "tools.recipe"');
  await refused(/no layer "tools".*`subimago build` makes it/, ['push']);

  writeFileSync(`${dir}/subimago.toml`, '[project]\nname = "acme/python"\nversion = "0.3.0"\nstate = "state"\n[release]\nlayer = "alpine"\ndata = ["/home", "/srv"]\n');
  await refused(/subimago remote set/, ['push']);
  await good('remote', 'set', server.url);
  assert.ok(readFileSync(`${dir}/subimago.toml`, 'utf8').startsWith(`remote = "${server.url}"\n[project]\n`));
  await refused(/not the address/, ['remote', 'set', 'https://me:password@server.example']);
  await good('push');

  // A damaged file is noticed here, not by who boots it.
  const chunk = `${dir}/state/store/${sha(Buffer.alloc(65536, 'x'))}`;
  writeFileSync(chunk, 'y');
  project('0.4.0', undefined, 'acme/other');
  const own = await startServer();
  try {
    await refused(/is damaged\. Nothing was released/, ['push', '--remote', own.url], { SUBIMAGO_PUSH_TOKEN: own.token });
    assert.deepEqual(await new Remote(own.url).releases(), []);
  } finally { await own.stop(); }
});
