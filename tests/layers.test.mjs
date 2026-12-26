import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { parseManifest, layerView, mergeStack, buildIndex, listDir, search, applyDataChecks, fmtMode, fmtBytes, compatibleStack, nextLayers, dependencyTree, buildLayer, joinLayers, stackId } from '../sdk/layers.js';
import { Subimago } from '../sdk/emulator.js';
import { parseCommands, plain } from '../sdk/recipe.js';
import { batches, downloadAhead, packBlobs, unpackBlobs, uploadLayer } from '../sdk/transfer.js';

const root = new URL('..', import.meta.url).pathname;
const D = (n) => n.repeat(64).slice(0, 64);
const m = (...lines) => parseManifest(`subimago-layer 1\nbuilt_on -\nsealed 0\n${lines.join('\n')}\n`);

test('parses every entry type and escaped names', () => {
  const p = m('D etc 755 0 0 5', 'F etc/a%20b 644 1 2 9 3 ' + D('a') + ':3', 'L etc/ln 777 0 0 0 a%20b', 'O opt 755 0 0 0', 'W gone');
  assert.deepEqual(p.entries.map((e) => [e.type, e.path]), [['dir', 'etc'], ['file', 'etc/a b'], ['link', 'etc/ln'], ['opaque', 'opt'], ['whiteout', 'gone']]);
  const f = p.entries[1];
  assert.deepEqual([f.size, f.mode, f.uid, f.gid, f.chunks], [3, 0o644, 1, 2, [{ digest: D('a'), len: 3 }]]);
  assert.equal(p.entries[2].target, 'a b');
  assert.throws(() => parseManifest('nope'));
  assert.throws(() => m('C dev 644 0 0 0'));
});

test('merging follows whiteout and opaque semantics, and remembers which layer supplied each path', () => {
  const base = m('D etc 755 0 0 0', 'F etc/motd 644 0 0 0 1 ' + D('1') + ':1', 'D etc/conf.d 755 0 0 0', 'F etc/conf.d/a 644 0 0 0 1 ' + D('2') + ':1', 'D bin 755 0 0 0', 'F bin/sh 755 0 0 0 0 -');
  const l1 = m('F etc/motd 644 0 0 0 2 ' + D('3') + ':2', 'W bin/sh', 'D opt 755 0 0 0', 'F opt/x 644 0 0 0 0 -');
  const l2 = m('O etc/conf.d 755 0 0 0', 'F etc/conf.d/b 644 0 0 0 0 -');
  const map = mergeStack([base, l1, l2]);
  assert.equal(map.get('etc/motd').layer, 1, 'overridden by layer 1');
  assert.equal(map.get('etc/motd').entry.size, 2);
  assert.ok(!map.has('bin/sh'), 'whiteout');
  assert.ok(map.has('bin'));
  assert.ok(!map.has('etc/conf.d/a'), 'opaque dir hides lower content');
  assert.equal(map.get('etc/conf.d/b').layer, 2);
  assert.equal(map.get('etc/conf.d').entry.type, 'dir');
  // removing a directory removes everything under it
  const l3 = m('W etc');
  assert.deepEqual([...mergeStack([base, l3]).keys()].sort(), ['bin', 'bin/sh']);
  // file replaced by directory and back
  const l4 = m('D etc/motd 755 0 0 0', 'F etc/motd/inner 644 0 0 0 0 -');
  assert.equal(mergeStack([base, l4]).get('etc/motd').entry.type, 'dir');
});

test('directory listing: directories first, sorted, with the supplying layer', () => {
  const map = mergeStack([m('D b 755 0 0 0', 'D a 755 0 0 0', 'F z 644 0 0 0 0 -', 'F c 644 0 0 0 0 -', 'F a/inner 644 0 0 0 0 -')]);
  const idx = buildIndex(map);
  assert.deepEqual(listDir(idx, map, '').map((e) => e.name), ['a', 'b', 'c', 'z']);
  assert.deepEqual(listDir(idx, map, 'a').map((e) => e.path), ['a/inner']);
  assert.deepEqual(listDir(idx, map, 'nope'), []);
  assert.deepEqual(search(map, 'INNER').map((e) => e.path), ['a/inner']);
  assert.equal(search(map, '', 2).length, 2, 'search is capped');
});

const report = (...statuses) => ({ ok: statuses.every((s) => s === 'ok'), error: null, layers: statuses.map((status, i) => ({ index: i, digest: D(String(i)), status, usable: status === 'ok', detail: '' })) });

test('missing or corrupt data makes a layer unusable and blocks everything above it', () => {
  const parsed = [m('F a 644 0 0 0 1 ' + D('a') + ':1'), m('F b 644 0 0 0 1 ' + D('b') + ':1'), m('F c 644 0 0 0 1 ' + D('c') + ':1')];
  const clean = applyDataChecks(report('ok', 'ok', 'ok'), parsed, new Map());
  assert.ok(clean.ok);
  const missing = applyDataChecks(report('ok', 'ok', 'ok'), parsed, new Map([[D('b'), 'missing']]));
  assert.deepEqual(missing.layers.map((l) => [l.status, l.usable]), [['ok', true], ['incomplete', false], ['blocked', false]]);
  assert.match(missing.layers[1].detail, /1 data chunk/);
  assert.equal(missing.ok, false);
  const corrupt = applyDataChecks(report('ok', 'ok', 'ok'), parsed, new Map([[D('a'), 'corrupt'], [D('c'), 'missing']]));
  assert.deepEqual(corrupt.layers.map((l) => l.status), ['corrupt', 'blocked', 'blocked'], 'the lowest problem wins; nothing above is trusted');
  // an already-bad layer stays as it was, and blocks the rest
  const bad = applyDataChecks(report('ok', 'invalid', 'ok'), parsed, new Map());
  assert.deepEqual(bad.layers.map((l) => l.status), ['ok', 'invalid', 'blocked']);
});

test('formatting helpers', () => {
  assert.equal(fmtMode('file', 0o755), '-rwxr-xr-x');
  assert.equal(fmtMode('dir', 0o700), 'drwx------');
  assert.equal(fmtBytes(1536), '1.5 KiB');
});

test('the real base layer parses and merges to the same entry count the builder reported', (t) => {
  const dir = `${root}image/cache/linux/`;
  if (!existsSync(`${dir}store/names/alpine.digest`)) return t.skip('run `make layer`');
  const p = parseManifest(readFileSync(`${dir}store/${readFileSync(`${dir}store/names/alpine.digest`, 'utf8').trim()}`, 'utf8'));
  const map = mergeStack([p]);
  assert.equal(map.size, p.entries.length, 'no path lost or invented by merging a single layer');
  const idx = buildIndex(map);
  assert.ok(listDir(idx, map, '').some((e) => e.name === 'bin'));
  assert.ok(listDir(idx, map, 'bin').length > 10);
});

test('a single layer is shown as its diff: files under unlisted parents are reachable, deletions are visible', () => {
  // The shape a guest commit produces: no entry for "opt" or "etc", only what changed.
  const diff = m('W etc/motd', 'D opt/demo 755 0 0 0', 'F opt/demo/note.txt 644 0 0 0 3 ' + D('a') + ':3', 'F root/.ash_history 600 0 0 0 0 -');
  assert.deepEqual(listDir(buildIndex(mergeStack([diff])), mergeStack([diff]), ''), [], 'merged view of a lone diff cannot reach them (the bug)');
  const map = layerView(diff, 3);
  const idx = buildIndex(map);
  assert.deepEqual(listDir(idx, map, '').map((e) => e.name), ['etc', 'opt', 'root']);
  assert.ok(listDir(idx, map, '').every((e) => e.entry.implicit), 'parents are marked as context');
  assert.deepEqual(listDir(idx, map, 'opt').map((e) => [e.name, !!e.entry.implicit]), [['demo', false]]);
  assert.deepEqual(listDir(idx, map, 'opt/demo').map((e) => e.name), ['note.txt']);
  const gone = listDir(idx, map, 'etc');
  assert.deepEqual(gone.map((e) => [e.name, e.entry.type]), [['motd', 'whiteout']], 'deletions are listed, not applied');
  assert.ok([...map.values()].every((v) => v.layer === 3));
  assert.deepEqual(search(map, 'note').map((e) => e.path), ['opt/demo/note.txt']);
});

test('dependencies decide which layers go together', () => {
  const l = (digest, chain, more) => ({ digest, chain, builtOn: chain ? 'x' : null, ...more });
  const listing = [l('base', null, { base: true }), l('a', ['base']), l('b', ['base', 'a']), l('c', ['base']), l('loose', null), { digest: 'lost', chain: null, builtOn: 'x' }];
  const next = (stack) => nextLayers(stack, listing).map((x) => x.digest);
  assert.deepEqual(next(['base']), ['a', 'c', 'loose']);
  assert.deepEqual(next(['base', 'a']), ['b', 'loose']);
  assert.ok(compatibleStack(['base', 'a', 'b'], listing));
  assert.ok(!compatibleStack(['base', 'b'], listing), 'without what it was built on');
  assert.ok(!compatibleStack(['base', 'a', 'c'], listing), 'built beside it, not on it');
  const { roots, children } = dependencyTree(listing);
  assert.deepEqual(roots.map((x) => x.digest), ['base', 'loose', 'lost']);
  assert.deepEqual(children.get('base').map((x) => x.digest), ['a', 'c']);
  assert.deepEqual(children.get('a').map((x) => x.digest), ['b']);
});

test('a layer with templates lists the values it needs, and its templates as files', () => {
  const d = 'a'.repeat(64);
  const m = parseManifest(`subimago-layer 1\nbuilt_on -\nsealed 0\nP API_KEY\nP USER\nT app.conf 600 0 0 0 5 ${d}:5\n`);
  assert.deepEqual(m.params, ['API_KEY', 'USER']);
  assert.equal(m.entries.length, 1);
  assert.deepEqual([m.entries[0].type, m.entries[0].template, m.entries[0].chunks[0].digest], ['file', true, d]);
});

test('a layer made in the page is one the Rust validator accepts, with its folders, links and deletions', async (t) => {
  const wasm = new URL('../target/wasm32-unknown-unknown/release/subimago_web.wasm', import.meta.url);
  if (!existsSync(wasm)) return t.skip('build the wasm module first');
  const enc = new TextEncoder();
  const sm = await Subimago.load(readFileSync(wasm));
  const baseText = 'subimago-layer 1\nbuilt_on -\nsealed 0\nD etc 755 0 0 0\nF etc/old 644 0 0 0 0 -\nL lib 777 0 0 0 usr/lib\nD root 700 0 0 0\n';
  const base = sm.putBlob(enc.encode(baseText));
  const below = mergeStack([parseManifest(baseText)]);
  const make = async (...items) => buildLayer(items, below, await stackId([base]));
  const big = new Uint8Array(150_000).fill(7);
  const layer = await make(
    { kind: 'file', path: '/etc/app.conf', mode: '600', bytes: enc.encode('key={{subimago:API_KEY}} {{subimago:B}}'), template: true },
    { kind: 'file', path: '/opt/my app/é%.bin', mode: '0755', bytes: big },
    { kind: 'file', path: '/root/empty', bytes: new Uint8Array(0) },
    { kind: 'link', path: '/opt-link', target: 'opt/my app' },
    { kind: 'delete', path: '/etc/old' },
    { kind: 'dir', path: '/opt.d/', mode: '1777' },
  );
  for (const b of layer.blobs) assert.equal(sm.putBlob(b.bytes), b.digest);
  assert.equal(layer.blobs.at(-1).digest, layer.digest, 'the manifest goes last');
  const report = sm.checkStack(base, [layer.digest]);
  assert.ok(report.ok, JSON.stringify(report.layers));
  assert.equal(report.layers[1].builtOn, true);
  const m = parseManifest(new TextDecoder().decode(layer.blobs.at(-1).bytes));
  assert.deepEqual(m.params, ['API_KEY', 'B']);
  assert.deepEqual(m.entries.map((e) => [e.type, e.path, e.mode.toString(8)]), [
    ['file', 'etc/app.conf', '600'], ['whiteout', 'etc/old', '0'], ['dir', 'opt', '755'], ['link', 'opt-link', '777'],
    ['dir', 'opt.d', '1777'], ['dir', 'opt/my app', '755'], ['file', 'opt/my app/é%.bin', '755'], ['file', 'root/empty', '644'],
  ], 'byte order; missing folders are added, existing ones (root is 700) left alone');
  assert.equal(m.entries[6].chunks.length, 3);

  sm.create({ ramMib: 16 });
  assert.throws(() => sm.attachFs(base, [layer.digest]), /needs a value for: API_KEY, B/);
  assert.throws(() => sm.attachFs(base, [layer.digest], { API_KEY: 'x', B: '' }), /empty/);
  sm.create({ ramMib: 16 });
  sm.attachFs(base, [layer.digest], { API_KEY: 'x', B: enc.encode('y') });
  assert.deepEqual(sm.fsChanges(), []);

  const file = (path, more = {}) => ({ kind: 'file', path, bytes: enc.encode('x'), ...more });
  for (const [items, why] of [
    [[], /empty/], [[file('/')], /not a usable path/], [[file('/a/../b')], /not a usable path/], [[file('/a'), file('a')], /twice/],
    [[file('/tmp/x')], /mounts something else/], [[file('/a', { mode: '4755' })], /not a mode/], [[file('/lib/x')], /is not a directory but a link/],
    [[file('/etc/old/x')], /is not a directory/], [[{ kind: 'delete', path: '/nope' }], /not there to delete/], [[file('/a', { template: true })], /no \{\{subimago/],
    [[file('/a', { template: true, bytes: enc.encode('{{subimago:a b}}') })], /malformed/], [[{ kind: 'link', path: '/a', target: '' }], /no target/],
  ]) await assert.rejects(make(...items), why);
});

test('commands are read like the RUN lines of a recipe', () => {
  assert.deepEqual(parseCommands('# tools\nRUN apk add \\\n  python3\n\n  ls -l\n'), ['apk add python3', 'ls -l']);
  assert.deepEqual(parseCommands(' \n'), []);
  for (const [text, why] of [['FROM alpine', /Build on/], ['BUILD cores=4', /memory, cores and disk/], ['COPY a /a', /add the files/], ['TEMPLATE a /a', /add the file above/], ['ENV A=1', /only RUN/], ['RUN', /needs a command/], ['ls \\', /last command/], ['x'.repeat(131_000), /too long/]]) assert.throws(() => parseCommands(text), why);
  assert.equal(plain('10%\r\x1b[32m100%\x1b[0m done\r'), '100% done');
  assert.equal(plain('\x1b7 10% ##\x1b8\x1b[0K\x1b7 11% ##\x1b8\x1b[0K(1/2) Installing x\r'), '(1/2) Installing x', 'as apk does it');
  assert.equal(plain('\r'), '');
});

test('templates join the layer the commands made', async () => {
  const enc = new TextEncoder();
  const text = `subimago-layer 1\nbuilt_on ${D('9')}\nsealed 0\nW etc/app\nF odd%ff 644 0 0 0 0 -\nF z 644 0 0 0 0 -\n`;
  const bytes = enc.encode(text);
  const layer = { digest: 'x', params: [], blobs: [{ digest: 'x', bytes }] };
  const extra = await buildLayer([{ kind: 'file', path: '/etc/app/conf', mode: '600', template: true, bytes: enc.encode('{{subimago:K}}') }], mergeStack([m('D etc 755 0 0 0')]), D('9'));
  const joined = await joinLayers(layer, extra);
  assert.deepEqual(joined.params, ['K']);
  assert.equal(joined.blobs.length, 2, 'the template and one manifest');
  const lines = new TextDecoder().decode(joined.blobs.at(-1).bytes).split('\n');
  assert.deepEqual(lines.slice(3).map((l) => l.split(' ').slice(0, 2).join(' ')), ['P K', 'O etc/app', 'T etc/app/conf', 'F odd%ff', 'F z', ''], 'a remade folder is opaque; names that are not UTF-8 survive');
});

test('an upload packs blobs into few requests, sends the manifest last, and resends what the store lost', async () => {
  const blobs = Array.from({ length: 100 }, (_, i) => ({ digest: i.toString(16).padStart(64, '0'), bytes: new Uint8Array(60_000).fill(i) }));
  const digest = 'f'.repeat(64);
  const all = [{ digest, bytes: new Uint8Array(9) }, ...blobs];
  assert.deepEqual(batches(blobs).flat(), blobs);
  assert.ok(batches(blobs).every((b) => packBlobs(b).length <= 2 << 20) && batches(blobs).length === 3);
  assert.deepEqual(batches([{ bytes: new Uint8Array(3 << 20) }]).length, 1, 'one blob over the limit goes alone');
  const realFetch = globalThis.fetch;
  try {
    for (const old of [false, true]) {
      const held = new Set(), sent = [];
      let dropped = false;
      globalThis.fetch = async (url, { body }) => {
        sent.push(url);
        if (url === 'blobs') {
          if (old) return new Response('', { status: 404 });
          for (let at = 0; at < body.length; ) { held.add(Buffer.from(body.subarray(at, at + 32)).toString('hex')); at += 36 + new DataView(body.buffer, at + 32).getUint32(0, true); }
        } else held.add(url.slice(5));
        return new Response('{}');
      };
      const missing = async (ds) => {
        if (held.size === 100 && !dropped) { dropped = true; held.delete(blobs[7].digest); } // cleaned up meanwhile
        return new Set(ds.filter((d) => !held.has(d)));
      };
      const seen = [];
      await uploadLayer({ digest, blobs: all, missing, progress: (d, t) => seen.push([d, t]) });
      assert.equal(held.size, 101);
      assert.equal(sent.at(-1), `blob/${digest}`);
      assert.equal(sent.filter((u) => u === `blob/${digest}`).length, 1);
      assert.deepEqual(seen.at(-1), [6_060_000, 6_060_000], 'all of it, and the one sent twice');
      if (!old) assert.equal(sent.length, 5);
    }
    globalThis.fetch = async () => new Response('', { status: 500 });
    await assert.rejects(uploadLayer({ digest, blobs: all, missing: async (ds) => new Set(ds) }), /answered 500/);
  } finally { globalThis.fetch = realFetch; }
});

test('layers are downloaded ahead in few requests, skipping what came in the meantime', async () => {
  const all = Array.from({ length: 60 }, (_, i) => ({ digest: i.toString(16).padStart(64, '0'), bytes: new Uint8Array(60_000).fill(i) }));
  assert.deepEqual(unpackBlobs(packBlobs(all)), all.map((b) => b.bytes));
  assert.throws(() => unpackBlobs(packBlobs(all).subarray(0, -1)), /malformed/);
  const realFetch = globalThis.fetch, asked = [], got = [];
  try {
    globalThis.fetch = async (url, { body }) => {
      const list = JSON.parse(body);
      asked.push(list);
      return new Response(packBlobs(all.filter((b) => list.includes(b.digest))));
    };
    await downloadAhead({ url: 'blobs/get', chunks: all.map((b) => ({ digest: b.digest, len: b.bytes.length })), wanted: (d) => d !== all[3].digest, store: (b) => got.push(b[0]) });
    assert.equal(asked.length, 2);
    assert.deepEqual(got.sort((x, y) => x - y), all.map((_, i) => i).filter((i) => i !== 3));
    globalThis.fetch = async () => new Response('', { status: 404 });
    await assert.rejects(downloadAhead({ url: 'x', chunks: [{ digest: all[0].digest, len: 1 }], wanted: () => true, store: () => {} }), /404/);
  } finally { globalThis.fetch = realFetch; }
});
