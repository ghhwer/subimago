// What this browser keeps for the user, in IndexedDB: copies of layers, and secrets. Used by the page's thread and the machine's worker.
//
// A copy of a layer saves downloads and is never trusted more than the server: whoever reads a blob checks its
// digest. Reading works without IndexedDB (nothing is there then); only writing reports that it is missing.

import { sha256hex, parseManifest } from './layers.js';
import { batches, each, getBlobs } from './transfer.js';

// blobs: digest -> bytes. layers: digest -> { digest, refs: [[digest, len]], complete }, where refs are the
// manifest and its chunks. secrets: name -> { name, value: string | Uint8Array }.
const STORES = { blobs: undefined, layers: 'digest', secrets: 'name' };

let opening = null;
function open() {
  return opening ??= new Promise((resolve, reject) => {
    if (!globalThis.indexedDB) throw new Error('this browser gives the page no storage');
    const r = indexedDB.open('subimago', 1);
    r.onupgradeneeded = () => { for (const [name, keyPath] of Object.entries(STORES)) r.result.createObjectStore(name, keyPath && { keyPath }); };
    r.onerror = () => reject(r.error);
    r.onsuccess = () => {
      r.result.onversionchange = () => { r.result.close(); opening = null; };
      r.result.onclose = () => { opening = null; };
      resolve(r.result);
    };
  }).catch((e) => { opening = null; throw e; });
}

/** One transaction. `work(tx)` makes its requests and may return a function that gives the result once all are done. */
async function transact(stores, mode, work) {
  const db = await open();
  return new Promise((resolve, reject) => {
    const tx = db.transaction(stores, mode);
    tx.onabort = () => reject(tx.error?.name === 'QuotaExceededError' ? new Error('this browser has no room left for it') : tx.error ?? new Error('storage failed'));
    const result = work(tx);
    tx.oncomplete = () => resolve(result?.());
  });
}
const readAll = (store) => transact([store], 'readonly', (tx) => { const r = tx.objectStore(store).getAll(); return () => r.result; }).catch(() => []);

// ---- layers ----

/** The layers kept here: [{ digest, refs, complete }]. One that is not complete was interrupted. */
export const keptLayers = () => readAll('layers');

/** The digests of all data that belongs to completely kept layers. */
export const keptDigests = async () => new Set((await keptLayers()).filter((l) => l.complete).flatMap((l) => l.refs.map(([d]) => d)));

/** Bytes the layers take, counting what they share once. */
export const keptBytes = (layers) => [...new Map(layers.flatMap((l) => l.refs)).values()].reduce((a, b) => a + b, 0);

/** The blobs kept here among `digests`: Map(digest -> bytes). Not verified. */
export async function keptBlobs(digests) {
  return transact(['blobs'], 'readonly', (tx) => {
    const got = digests.map((d) => [d, tx.objectStore('blobs').get(d)]);
    return () => new Map(got.filter(([, r]) => r.result).map(([d, r]) => [d, r.result]));
  }).catch(() => new Map());
}

/**
 * Keep every layer of `stack`. `progress(done, total)` is called with bytes. What arrived stays when this is
 * interrupted, so trying again downloads only the rest. `url`: where the server is.
 */
export async function keepLayers(stack, { url = '', progress = () => {}, signal } = {}) {
  const fetchOne = async (digest) => {
    const r = await fetch(`${url}blob/${digest}`, { signal });
    if (!r.ok) throw new Error(`the server answered ${r.status} for ${digest.slice(0, 12)}…`);
    const bytes = new Uint8Array(await r.arrayBuffer());
    if ((await sha256hex(bytes)) !== digest) throw new Error(`${digest.slice(0, 12)}… is damaged on the server`);
    return bytes;
  };
  const whole = new Set((await keptLayers()).filter((l) => l.complete).map((l) => l.digest));
  const rows = await Promise.all(stack.filter((d) => !whole.has(d)).map(async (digest) => {
    const manifest = await fetchOne(digest);
    const chunks = parseManifest(new TextDecoder().decode(manifest)).entries.flatMap((e) => e.chunks.map((c) => [c.digest, c.len]));
    return { manifest, row: { digest, refs: [...new Map([[digest, manifest.length], ...chunks])], complete: false } };
  }));
  // The rows come first: they say whose the data is, also if the page is closed halfway.
  await transact(['blobs', 'layers'], 'readwrite', (tx) => {
    for (const { manifest, row } of rows) {
      tx.objectStore('blobs').put(manifest, row.digest);
      tx.objectStore('layers').put(row);
    }
  });
  const all = new Map(rows.flatMap(({ row }) => row.refs));
  const here = new Set(await transact(['blobs'], 'readonly', (tx) => { const r = tx.objectStore('blobs').getAllKeys(); return () => r.result; }));
  const rest = [...all].filter(([d]) => !here.has(d)).map(([digest, len]) => ({ digest, len }));
  const total = rest.reduce((n, c) => n + c.len, 0);
  let done = 0;
  progress(done, total);
  await each(batches(rest, undefined, (c) => c.len), 4, async (list) => {
    signal?.throwIfAborted();
    const got = new Map();
    const many = await getBlobs(`${url}blobs/get`, list.map((c) => c.digest), signal).catch((e) => { if (e.status !== 404) throw e; return []; });
    for (const bytes of many) got.set(await sha256hex(bytes), bytes);
    // What it left out or damaged, or all of it from a server that only gives one blob at a time.
    for (const { digest } of list) if (!got.has(digest)) got.set(digest, await fetchOne(digest));
    await transact(['blobs'], 'readwrite', (tx) => {
      for (const { digest } of list) tx.objectStore('blobs').put(got.get(digest).slice(), digest); // a view would bring its whole reply along
    });
    done += list.reduce((n, c) => n + c.len, 0);
    progress(done, total);
  });
  await transact(['layers'], 'readwrite', (tx) => { for (const { row } of rows) tx.objectStore('layers').put({ ...row, complete: true }); });
}

/** Remove the copies of these layers (all of them without `digests`), and the data no other kept layer uses. */
export function dropLayers(digests) {
  return transact(['blobs', 'layers'], 'readwrite', (tx) => {
    const blobs = tx.objectStore('blobs'), layers = tx.objectStore('layers');
    if (!digests) { blobs.clear(); layers.clear(); return; }
    const r = layers.getAll();
    r.onsuccess = () => {
      const gone = r.result.filter((l) => digests.includes(l.digest));
      const used = new Set(r.result.filter((l) => !gone.includes(l)).flatMap((l) => l.refs.map(([d]) => d)));
      for (const l of gone) {
        layers.delete(l.digest);
        for (const [d] of l.refs) if (!used.has(d)) blobs.delete(d);
      }
    };
  });
}

// ---- secrets ----

export const SECRET_NAME = /^[A-Za-z_][A-Za-z0-9_]{0,63}$/; // as in a {{subimago:NAME}} placeholder

/** Map(name -> value), sorted by name. */
export const savedSecrets = async () => new Map((await readAll('secrets')).map((s) => [s.name, s.value]));

export async function saveSecret(name, value) {
  if (!SECRET_NAME.test(name)) throw new Error('a name is letters, digits and _, and does not start with a digit');
  if (!value?.length) throw new Error(`${name} has no value`);
  await transact(['secrets'], 'readwrite', (tx) => { tx.objectStore('secrets').put({ name, value }); });
}

export const deleteSecret = (name) => transact(['secrets'], 'readwrite', (tx) => { tx.objectStore('secrets').delete(name); });

/** The value in a file the user picked. */
export async function secretFromFile(file) {
  const bytes = new Uint8Array(await file.arrayBuffer());
  // Editors end a file with a newline that is not part of the value (the CLI does the same).
  return bytes.at(-1) === 10 ? bytes.slice(0, bytes.at(-2) === 13 ? -2 : -1) : bytes;
}
