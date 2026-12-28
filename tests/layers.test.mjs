// How the SDK reads layers, and how it gets their data from a server.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { parseManifest } from '../sdk/layers.js';
import { batches, downloadAhead, unpackBlobs } from '../sdk/transfer.js';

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

test('a layer with templates lists the values it needs, and its templates as files', () => {
  const d = 'a'.repeat(64);
  const m = parseManifest(`subimago-layer 1\nbuilt_on -\nsealed 0\nP API_KEY\nP USER\nT app.conf 600 0 0 0 5 ${d}:5\n`);
  assert.deepEqual(m.params, ['API_KEY', 'USER']);
  assert.equal(m.entries.length, 1);
  assert.deepEqual([m.entries[0].type, m.entries[0].template, m.entries[0].chunks[0].digest], ['file', true, d]);
});

/** As `POST /blobs/get` replies. */
const packBlobs = (blobs) => new Uint8Array(Buffer.concat(blobs.flatMap(({ digest, bytes }) => { const n = Buffer.alloc(4); n.writeUInt32LE(bytes.length); return [Buffer.from(digest, 'hex'), n, bytes]; })));

test('blobs are asked for in groups of 2 MiB', () => {
  const blobs = Array.from({ length: 100 }, (_, i) => ({ digest: i.toString(16).padStart(64, '0'), bytes: new Uint8Array(60_000).fill(i) }));
  assert.deepEqual(batches(blobs).flat(), blobs);
  assert.ok(batches(blobs).every((b) => packBlobs(b).length <= 2 << 20) && batches(blobs).length === 3);
  assert.deepEqual(batches([{ bytes: new Uint8Array(3 << 20) }]).length, 1, 'one blob over the limit goes alone');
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
