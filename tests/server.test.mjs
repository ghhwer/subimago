// subimago-server as `subimago push` and web apps meet it: releases that go in and come out, and who may do what. What the network carries
// is in tests/relay-e2e.test.mjs; the command line's side is in tests/push.test.mjs. Needs `cargo build -p subimago-server`.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, utimesSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { batches } from '../sdk/transfer.js';
import { makeRelease, pack, push, pushTo, putRelease, runServer, sha, startServer } from './start-server.mjs';

const APP = 'https://app.example';
let server;
const get = (path, o) => fetch(`${server.url}/${path}`, o);
const text = async (r) => { r = await r; return [r.status, (await r.text()).trim()]; };
const here = () => readdirSync(server.data, { recursive: true }).sort();

before(async () => {
  server = await startServer();
  assert.ok(server, 'needs `cargo build -p subimago-server`');
});
after(() => server?.stop());

test('a release goes in with a push, and comes out by its name', async () => {
  assert.deepEqual(await (await get('releases')).json(), []);
  const one = makeRelease({ layers: [['D etc 755 0 0 0', 'F etc/a 644 0 0 0 {hello}'], ['F etc/b 644 0 0 0 {world}']], data: ['/home'] });
  assert.equal(one.files.size, 6);
  assert.deepEqual(await text(pushTo(server, 'POST', 'have', [...one.files.keys(), ''].join('\n'))), [200, [...one.files.keys()].join('\n')], 'all of it is lacking');

  // Before the release itself arrives, nobody sees anything of it.
  const [last, ...most] = [...one.files.values()].reverse();
  assert.equal((await pushTo(server, 'POST', 'blobs', pack(most))).status, 200);
  const [status, why] = await text(putRelease(server, one));
  assert.equal(status, 424);
  assert.match(why, /1 of its files are not here/);
  assert.deepEqual([await (await get('releases')).json(), (await get('releases/acme/python')).status], [[], 404]);
  await pushTo(server, 'POST', 'blobs', pack([last]));
  assert.deepEqual(await text(putRelease(server, one)), [200, 'pushed']);
  assert.deepEqual(await text(putRelease(server, one)), [200, 'it was there already']);

  await push(server, makeRelease({ version: 'dev' }));
  await push(server, makeRelease({ version: '0.10.0', data: ['/home'] }));
  await push(server, makeRelease({ version: '0.11.0', data: ['/home'] }));
  await push(server, makeRelease({ name: 'acme/unfinished', version: 'dev' }));
  assert.deepEqual(await (await get('releases')).json(), [{ name: 'acme/python', versions: ['0.11.0', '0.10.0', '0.1.0'], dev: true }, { name: 'acme/unfinished', versions: [], dev: true }]);
  assert.match(await (await get('releases/acme/python')).text(), /\nversion 0\.11\.0\n/, 'the newest, as numbers');
  assert.equal(await (await get('releases/acme/python/0.1.0')).text(), one.text);
  assert.match(await (await get('releases/acme/python/dev')).text(), /\nversion dev\n/);
  assert.deepEqual(await text(get('releases/acme/unfinished')), [404, 'acme/unfinished has no version yet, only acme/unfinished@dev']);
  for (const [d, b] of one.files) assert.ok(Buffer.from(await (await get(`blob/${d}`)).arrayBuffer()).equals(b));
  assert.deepEqual(readdirSync(`${server.data}/incoming`), []);

  const listed = runServer('list', '--data', server.data);
  assert.deepEqual(listed.stdout.split('\n').map((l) => l.split(' ')[0]), ['acme/python@dev', 'acme/python@0.11.0', 'acme/python@0.10.0', 'acme/python@0.1.0', 'acme/unfinished@dev', '']);
});

test('a version never changes, goes up only, and keeps its data directories; dev may change', async () => {
  const name = 'acme/rules', v = (version, more) => makeRelease({ name, version, data: ['/home'], ...more });
  await push(server, v('1.2.0'));
  for (const [r, why] of [[v('1.2.0', { kernel: 'another' }), /never changes/], [v('1.1.9'), /at 1\.2\.0 already/], [v('1.3.0', { data: ['/home', '/srv'] }), /cannot change/]]) await assert.rejects(push(server, r), why);
  await push(server, v('dev'));
  await push(server, v('dev', { kernel: 'another', data: ['/srv'] }));
  assert.match(await (await get(`releases/${name}/dev`)).text(), /data \/srv/);
  assert.match(await (await get(`releases/${name}`)).text(), /version 1\.2\.0/);
});

test('a release that is not right is refused, whatever it claims', async () => {
  const good = makeRelease({ name: 'acme/bad' });
  const cases = [
    [{ ...good, version: '0.2.0' }, /this is acme\/bad@0\.1\.0/],
    [{ ...good, text: good.text.replace('release 1', 'release 2') }, /another format/],
    [{ ...good, text: `${good.text}secret KEY\n` }, /which secrets/],
    [{ ...good, text: good.text.replace(/kernel (\S+) \d+/, 'kernel $1 5') }, /another length/],
    [makeRelease({ name: 'acme/bad', layers: [['F nodir/x 644 0 0 0 {x}']] }), /no parent/],
    [makeRelease({ name: 'acme/bad', layers: [['P KEY', 'T conf 600 0 0 0 {k={{subimago:KEY}}}']] }), /which secrets/],
  ];
  const wrong = makeRelease({ name: 'acme/bad', layers: [['D a 755 0 0 0'], ['D b 755 0 0 0'], ['D c 755 0 0 0']] });
  cases.push([{ ...wrong, text: wrong.text.replace(`layer ${wrong.layers[1]}\n`, '') }, /other layers/]);
  for (const [r, why] of cases) await assert.rejects(push(server, r), why);
  for (const path of ['acme/bad/..%2F..%2Fx', '..%2F..%2Fx/bad/0.1.0', 'acme/Bad/0.1.0', 'acme/bad/1']) assert.equal((await pushTo(server, 'PUT', `releases/${path}`, good.text)).status, 422, path);
  assert.equal((await get('releases/acme/bad')).status, 404);

  const before = here();
  for (const body of ['x', pack(['a']).subarray(0, -1), Buffer.concat([Buffer.alloc(32), pack(['a']).subarray(32)])]) assert.equal((await pushTo(server, 'POST', 'blobs', body)).status, 400);
  assert.deepEqual(here(), before);
});

test('pushing again repairs what was damaged on the server', async () => {
  const r = await push(server, makeRelease({ name: 'acme/hurt', layers: [['F a 644 0 0 0 {some data}'], ['F b 644 0 0 0 {more}']] }));
  for (const d of [sha('some data'), r.layers[1]]) {
    appendFileSync(`${server.data}/blobs/${d}`, 'x');
    assert.equal((await putRelease(server, r)).status, 424);
    assert.deepEqual(await text(pushTo(server, 'POST', 'have', d)), [200, d], 'the damaged file is gone');
    assert.deepEqual(await text(pushTo(server, 'POST', 'blobs', pack([r.files.get(d)]))), [200, '']);
    assert.deepEqual(await text(putRelease(server, r)), [200, 'it was there already']);
  }
});

test('a removed release is gone for apps, and its version is not used again', async () => {
  const name = 'acme/gone', v = (version, more) => makeRelease({ name, version, data: ['/home'], ...more });
  const remove = (which, ...more) => { const r = runServer('remove', which, ...more, '--data', server.data); return [r.status, (r.stdout + r.stderr).trim()]; };
  const removed = (which) => { const [status, said] = remove(which, '--yes'); assert.equal(status, 0, said); assert.ok(said.startsWith(`removed ${which}.`)); };
  for (const x of ['0.1.0', '0.2.0', '99.0.0', 'dev']) await push(server, v(x));
  for (const [args, why] of [[[`${name}@99.0.0`], /--yes/], [[name, '--yes'], /which version/], [[`${name}@0.3.0`, '--yes'], /there is no/], [['../x@dev', '--yes'], /name/], [[`${name}@../dev`, '--yes'], /version/], [[`${name}@dev`, '--force'], /unknown option --force/], [['--yess'], /unknown option --yess/]]) {
    const [status, said] = remove(...args);
    assert.deepEqual([status, why.test(said)], [2, true], said);
  }
  assert.deepEqual((await (await get('releases')).json()).find((r) => r.name === name), { name, versions: ['99.0.0', '0.2.0', '0.1.0'], dev: true });

  // A mistake is taken back, and the versions go on from the one before.
  removed(`${name}@99.0.0`);
  assert.match(await (await get(`releases/${name}`)).text(), /version 0\.2\.0/);
  assert.deepEqual(await text(get(`releases/${name}/99.0.0`)), [404, `${name}@99.0.0 was removed`]);
  assert.match(remove(`${name}@99.0.0`, '--yes')[1], /removed already/);
  for (const r of [v('99.0.0'), v('99.0.0', { kernel: 'another' })]) await assert.rejects(push(server, r), /409 .*not used again/);
  await push(server, v('0.3.0'));

  removed(`${name}@dev`);
  await push(server, v('dev'));
  // Also when all are gone, the folders of the users' files are what they were.
  for (const x of ['0.1.0', '0.2.0', '0.3.0', 'dev']) removed(`${name}@${x}`);
  assert.equal((await (await get('releases')).json()).some((r) => r.name === name), false);
  assert.equal((await get(`releases/${name}`)).status, 404);
  await assert.rejects(push(server, v('1.0.0', { data: [] })), /cannot change/);
  await push(server, v('1.0.0'));
});

test('prune deletes what no release has used for a day, and nothing if one is damaged', async () => {
  const own = await startServer();
  try {
    const at = (d) => `${own.data}/blobs/${d}`, has = (t) => existsSync(at(sha(t)));
    const older = (hours) => { const t = Date.now() / 1000 - hours * 3600; for (const f of readdirSync(`${own.data}/blobs`)) utimesSync(at(f), t, t); };
    const prune = (...args) => { const r = runServer('prune', ...args, '--data', own.data); return r.status ? r.stderr : r.stdout.trim(); };
    const make = (version, only) => makeRelease({ version, layers: [['F a 644 0 0 0 {shared}', `F b 644 0 0 0 {${only}}`]] });
    const one = await push(own, make('0.1.0', 'only in one')), two = await push(own, make('0.2.0', 'only in two'));
    await push(own, make('dev', 'the first dev'));
    await pushTo(own, 'POST', 'blobs', pack(['never finished']));
    writeFileSync(`${own.data}/blobs/README`, 'not ours');
    older(23);
    assert.match(prune(), /^removed 0 unused files, 0 B; 1 kept/);
    older(25);
    assert.match(prune('--dry-run'), /^1 unused files, 14 B$/);
    assert.ok(has('never finished'));
    assert.match(prune(), /^removed 1 unused files, 14 B$/);
    assert.ok(!has('never finished') && has('the first dev') && existsSync(`${own.data}/blobs/README`));

    // What was in use until just now stays, however old: an app may be loading it.
    await push(own, make('dev', 'the second dev'));
    assert.equal(runServer('remove', 'acme/python@0.1.0', '--yes', '--data', own.data).status, 0);
    assert.match(prune(), /^removed 0 unused files, 0 B; 4 kept/, 'two layers and what only they had');
    older(25);

    // It cannot know what a damaged release uses.
    const layer = readFileSync(at(two.layers[0]));
    writeFileSync(at(two.layers[0]), 'x');
    assert.match(prune(), /nothing was deleted, because acme\/python@0\.2\.0 is damaged/);
    writeFileSync(`${own.data}/releases/acme/python/0.3.0`, 'x');
    writeFileSync(at(two.layers[0]), layer);
    assert.match(prune(), /nothing was deleted, because acme\/python@0\.3\.0 is damaged/);
    assert.ok(has('only in one'));
    assert.equal(runServer('remove', 'acme/python@0.3.0', '--yes', '--data', own.data).status, 0, 'a damaged one can be removed');

    assert.match(prune(), /^removed 4 unused files/);
    assert.deepEqual([has('only in one'), has('the first dev'), has('only in two'), has('the second dev'), has('shared')], [false, false, true, true, true]);
    for (const [d, b] of two.files) assert.ok(readFileSync(at(d)).equals(b));
    assert.equal(prune(), 'removed 0 unused files, 0 B');
    // What it deleted can be pushed again.
    assert.equal((await putRelease(own, { ...one, version: '0.4.0', text: one.text.replace('0.1.0', '0.4.0') })).status, 424);
    await push(own, make('0.4.0', 'only in one'));
  } finally { await own.stop(); }
});

test('only who has the token can push, never a web page, and a new token ends the old one', async () => {
  const before = here(), r = makeRelease({ name: 'acme/not-mine' });
  const all = [['POST', 'have', ''], ['POST', 'blobs', pack(['x'])], ['PUT', 'releases/acme/not-mine/0.1.0', r.text]];
  for (const [method, path, body] of all) {
    for (const [headers, status] of [[{ Authorization: '' }, 401], [{ Authorization: 'Bearer wrong' }, 401], [{ Origin: APP }, 403], [{ Origin: 'http://localhost:8000' }, 403]]) {
      assert.equal((await pushTo(server, method, path, body, headers)).status, status, `${path} ${JSON.stringify(headers)}`);
    }
  }
  for (const [method, path] of [['PUT', 'blob/x'], ['DELETE', 'releases/acme/python/0.1.0'], ['PUT', 'releases/acme/python/9.0.0'], ['DELETE', `blob/${sha('hello')}`]]) assert.ok([404, 405].includes((await get(path, { method })).status), path);
  assert.deepEqual(here(), before);

  assert.ok(!readFileSync(`${server.data}/server.toml`, 'utf8').includes(server.token), 'it is not kept');
  const old = { ...server };
  server.token = runServer('token', '--data', server.data).stdout.trim();
  assert.deepEqual([(await pushTo(old, 'POST', 'have', '')).status, (await pushTo(server, 'POST', 'have', '')).status], [401, 200]);
});

test('its folder is made once, and is not taken for one if it is something else', async () => {
  const dir = mkdtempSync(`${tmpdir()}/subimago-folder-`);
  try {
    const fails = (why, ...args) => { const r = runServer(...args, '--data', dir); assert.equal(r.status, 2); assert.match(r.stderr, why); };
    fails(/subimago-server init/, 'list');
    writeFileSync(`${dir}/mine`, '');
    fails(/other files/, 'init');
    rmSync(`${dir}/mine`);
    assert.match(runServer('init', '--data', dir).stdout, /^[0-9a-f]{64}\n$/, 'the token and nothing else');
    fails(/already/, 'init');
    const settings = readFileSync(`${dir}/server.toml`, 'utf8');
    writeFileSync(`${dir}/server.toml`, settings.replace('format = 1', 'format = 2'));
    fails(/another version/, 'list');
    writeFileSync(`${dir}/server.toml`, settings);
    writeFileSync(`${dir}/incoming/half`, 'x');
    const s = await startServer('--data', dir);
    await s.stop();
    assert.deepEqual(readdirSync(`${dir}/incoming`), [], 'what an upload left is removed');
    for (const args of [['start'], []]) assert.equal(runServer(...args).status, 2);
  } finally { rmSync(dir, { recursive: true }); }
});

test('only releases and files of the store can be read', async () => {
  writeFileSync(`${server.data}/blobs/notes.txt`, 'mine');
  mkdirSync(`${server.data}/releases/Other/x`, { recursive: true });
  for (const path of ['', 'server.toml', 'blob/notes.txt', 'blob/..%2Fserver.toml', `blob/${sha('nope')}`, 'releases/acme', 'releases/acme/python/..%2F..%2F..%2Fserver.toml', 'releases/..%2F..%2F/server.toml', 'releases/acme/python/9.9.9',
    'releases/acme/none', 'layers', 'bootable', 'guest/Image', 'have', 'sdk/index.js', 'index.html']) {
    assert.equal((await get(path)).status, 404, path);
  }
  assert.ok(!(await (await get('releases')).json()).some((r) => /Other/.test(r.name)));
});

test('files come one at a time or many', async () => {
  await pushTo(server, 'POST', 'blobs', pack(['one', 'two', '']));
  const r = await get(`blob/${sha('one')}`);
  assert.deepEqual([await r.text(), r.headers.get('content-type')], ['one', 'application/octet-stream']);
  const many = (body) => get('blobs/get', { method: 'POST', body: JSON.stringify(body) });
  const got = Buffer.from(await (await many(['two', 'absent', '', 'one', 'two'].map(sha))).arrayBuffer());
  assert.deepEqual(got, pack(['two', '', 'one']), 'in order, each once, without what is not there');
  for (const bad of ['', '{}', '[1]', '["x"]', `["${sha('one')}"`, `["../${sha('one')}"]`]) assert.equal((await get('blobs/get', { method: 'POST', body: bad })).status, 400, bad);
  assert.equal((await pushTo(server, 'POST', 'have', '../x')).status, 400);

  // A reply is 16 MiB at most. A larger file is left out, and what is after it is not; it comes on its own.
  const [a, b, big] = [7, 10, 20].map((n) => Buffer.alloc(n << 20, n));
  assert.equal((await pushTo(server, 'POST', 'blobs', pack([a, b, big]))).status, 200);
  const size = async (...f) => (await (await many(f.map(sha))).arrayBuffer()).byteLength;
  assert.deepEqual([await size(a, b), await size(big, a), await size(a, big)], [(7 << 20) + 36, (7 << 20) + 36, (7 << 20) + 36]);
  assert.equal(await size(big), 0);
  for (const method of ['GET', 'HEAD']) {
    const whole = await get(`blob/${sha(big)}`, { method });
    assert.deepEqual([whole.status, whole.headers.get('content-length'), (await whole.arrayBuffer()).byteLength], [200, String(20 << 20), method === 'GET' ? 20 << 20 : 0], method);
  }
});

test('a list of files may be as long as the longest of the SDK, and not much longer', async () => {
  const list = (n) => Array.from({ length: n }, (_, i) => sha(String(i)));
  // So many fit in one request if they are empty.
  const [{ length }] = batches(Array(100_000).fill({ len: 0 }), undefined, (c) => c.len);
  const ask = async (body) => (await get('blobs/get', { method: 'POST', body })).status;
  const longest = JSON.stringify(list(length));
  assert.ok(longest.length > 3 << 20, `${longest.length}`);
  assert.equal(await ask(longest), 200);
  assert.deepEqual([await ask(longest.padEnd(4 << 20)), await ask(longest.padEnd((4 << 20) + 1))], [200, 413]);
  assert.equal((await pushTo(server, 'POST', 'have', `${list(70_000).join('\n')}\n`)).status, 200, 'a push may ask for more');
});

test('large files are read as they are sent, not kept whole in memory, and one that is deleted meanwhile arrives', async () => {
  const own = await startServer();
  const [one, many] = [32, 15].map((n) => Buffer.alloc(n << 20, n));
  for (const b of [one, many]) writeFileSync(`${own.data}/blobs/${sha(b)}`, b); // not pushed: that would leave memory in use
  const memory = () => Number(spawnSync('ps', ['-o', 'rss=', '-p', String(own.pid)], { encoding: 'utf8' }).stdout) / 1024;
  try {
    for (const [file, path, o, want] of [
      [one, `blob/${sha(one)}`, {}, one],
      [many, 'blobs/get', { method: 'POST', body: JSON.stringify([sha(many)]) }, pack([many])],
    ]) {
      const idle = memory();
      assert.ok(idle > 0);
      // Eight at once, and nobody reads yet.
      const all = await Promise.all(Array.from({ length: 8 }, () => fetch(`${own.url}/${path}`, o)));
      await new Promise((r) => setTimeout(r, 300));
      const more = memory() - idle;
      assert.ok(more < 48, `${path}: ${more.toFixed(0)} MiB more for 8 replies of ${file.length >> 20} MiB`);
      rmSync(`${own.data}/blobs/${sha(file)}`);
      for (const r of all) assert.ok(Buffer.from(await r.arrayBuffer()).equals(want));
    }
  } finally { await own.stop(); }
});

test('a page from anywhere may read the releases, also one that is isolated', async () => {
  for (const [path, o] of [['releases', {}], ['releases/acme/python', {}], [`blob/${sha('hello')}`, {}], ['blob/none', {}], ['blobs/get', { method: 'POST', body: '[]' }]]) {
    const r = await get(path, { ...o, headers: { Origin: APP } });
    assert.deepEqual([r.headers.get('access-control-allow-origin'), r.headers.get('cross-origin-resource-policy')], ['*', 'cross-origin'], path);
  }
  const r = await get('relay/v1/session/x/exchange?wait=0', { method: 'OPTIONS', headers: { Origin: APP, 'Access-Control-Request-Method': 'POST', 'Access-Control-Request-Headers': 'authorization,content-type' } });
  assert.deepEqual([r.ok, r.headers.get('access-control-allow-headers'), Number(r.headers.get('access-control-max-age')) > 0], [true, 'authorization,content-type', true]);
});

const session = async (s, origin, token) => {
  const headers = { ...(origin && { Origin: origin }), ...(token && { Authorization: `Bearer ${token}` }) };
  const r = await fetch(`${s.url}/relay/v1/session`, { method: 'POST', headers });
  assert.equal(r.headers.get('access-control-allow-origin'), '*', 'the page can read why');
  if (r.ok) await fetch(`${s.url}/relay/v1/session/${(await r.json()).id}`, { method: 'DELETE', headers });
  return r.status;
};

test('the network is for pages on this computer, unless apps are named', async () => {
  const asked = async (s, ...origins) => { const out = []; for (const o of origins) out.push(await session(s, o)); return out; };
  assert.deepEqual(await asked(server, 'http://localhost:8000', 'http://127.0.0.1:3000', undefined), [200, 200, 200]);
  assert.deepEqual(await asked(server, APP, 'null', 'http://localhost.evil.example', server.url.replace('127.0.0.1', 'rebound.example')), [403, 403, 403, 403]);
  const s = await startServer('--app', APP, '--app', 'http://other.example:8080/');
  try {
    assert.deepEqual(await asked(s, APP, 'http://other.example:8080', 'http://app.example', 'http://localhost:8000'), [200, 200, 403, 403]);
  } finally { await s.stop(); }
});

test('the network can ask for a token, and can be left out', async () => {
  const s = await startServer('--network-token', 't0k'), none = await startServer('--no-network');
  try {
    assert.deepEqual([await session(s, 'http://localhost'), await session(s, 'http://localhost', 'wrong'), await session(s, 'http://localhost', 't0k'), await session(s, APP, 't0k')], [401, 401, 200, 403]);
    assert.equal((await fetch(`${s.url}/releases`)).status, 200, 'reading needs none');
    assert.equal((await fetch(`${none.url}/relay/v1/health`)).status, 404);
    assert.equal((await fetch(`${none.url}/releases`)).status, 200);
  } finally { await s.stop(); await none.stop(); }
});

test('what it cannot do it says at once', async () => {
  for (const [args, why] of [[['--app', 'app.example'], /https:\/\/app\.example/], [['--network-token'], /--network-token needs a value/], [['--listen', '256.0.0.1:1'], /256\.0\.0\.1/], [['--kernels', 'x'], /unknown option/], [['--data', '/nowhere'], /subimago-server init/]]) {
    await assert.rejects(startServer(...args), why);
  }
  const open = await startServer('--listen', '0.0.0.0:0');
  try { assert.match(open.said(), /other computers can reach.*no --network-token/); } finally { await open.stop(); }
});
