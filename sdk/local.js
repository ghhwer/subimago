// What this browser keeps for the user, in IndexedDB: copies of releases, and secrets. Used by the page's thread and the machine's worker.
//
// A copy saves downloads and is never trusted more than the server: whoever reads a blob checks its
// digest. Reading works without IndexedDB (nothing is there then); only writing reports that it is missing.

import { sha256hex, parseManifest } from './layers.js';
import { batches, each, getBlobs } from './transfer.js';

// blobs: digest -> bytes. releases: digest -> { digest, name, version, refs: [[digest, len]], complete }, where refs are all it is made
// of. secrets: name -> { name: a key, secret, release: { server, name }, value: string | Uint8Array }. Rows saved before secrets
// belonged to a release are { name, value }: their key is the secret's name.
const STORES = { blobs: undefined, releases: 'digest', secrets: 'name' };
const VERSION = 2; // 1 kept layers

let opening = null;
function open() {
  return opening ??= new Promise((resolve, reject) => {
    if (!globalThis.indexedDB) throw new Error('this browser gives the page no storage');
    const r = indexedDB.open('subimago', VERSION);
    r.onupgradeneeded = () => {
      const db = r.result;
      if (db.objectStoreNames.contains('layers')) { db.deleteObjectStore('layers'); db.deleteObjectStore('blobs'); }
      for (const [name, keyPath] of Object.entries(STORES)) if (!db.objectStoreNames.contains(name)) db.createObjectStore(name, keyPath && { keyPath });
    };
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

// ---- releases ----

/** The releases kept here: [{ name, version, bytes, complete }]. One that is not complete was interrupted. What releases share is there once, and counted in each. */
export const keptReleases = async () => (await readAll('releases')).map(({ name, version, refs, complete }) => ({ name, version, bytes: refs.reduce((n, [, len]) => n + len, 0), complete }));

/** The blobs kept here among `digests`: Map(digest -> bytes). Not verified. */
export async function keptBlobs(digests) {
  return transact(['blobs'], 'readonly', (tx) => {
    const got = digests.map((d) => [d, tx.objectStore('blobs').get(d)]);
    return () => new Map(got.filter(([, r]) => r.result).map(([d, r]) => [d, r.result]));
  }).catch(() => new Map());
}

/**
 * Keep a release: { digest, name, version, kernel, initramfs, layers }. `progress(done, total)` is called with bytes. What arrived stays
 * when this is interrupted, so trying again downloads only the rest. `url`: where the server is.
 */
export async function keepRelease({ digest: id, name, version, kernel, initramfs, layers }, { url = '', progress = () => {}, signal } = {}) {
  const fetchOne = async (digest) => {
    const r = await fetch(`${url}blob/${digest}`, { signal });
    if (!r.ok) throw new Error(`the server answered ${r.status} for ${digest.slice(0, 12)}…`);
    const bytes = new Uint8Array(await r.arrayBuffer());
    if ((await sha256hex(bytes)) !== digest) throw new Error(`${digest.slice(0, 12)}… is damaged on the server`);
    return bytes;
  };
  const kept = await keptBlobs(layers);
  const manifests = await Promise.all(layers.map(async (d) => {
    const copy = kept.get(d);
    return [d, copy && (await sha256hex(copy)) === d ? copy : await fetchOne(d)];
  }));
  const chunks = manifests.flatMap(([, m]) => parseManifest(new TextDecoder().decode(m)).entries.flatMap((e) => e.chunks.map((c) => [c.digest, c.len])));
  const all = new Map([[kernel.digest, kernel.bytes], [initramfs.digest, initramfs.bytes], ...manifests.map(([d, m]) => [d, m.length]), ...chunks]);
  const row = { digest: id, name, version, refs: [...all], complete: false };
  // The row comes first: it says whose the data is, also if the page is closed halfway.
  await transact(['blobs', 'releases'], 'readwrite', (tx) => {
    for (const [d, m] of manifests) tx.objectStore('blobs').put(m, d);
    tx.objectStore('releases').put(row);
  });
  const here = new Set(await transact(['blobs'], 'readonly', (tx) => { const r = tx.objectStore('blobs').getAllKeys(); return () => r.result; }));
  const rest = [...all].filter(([d]) => !here.has(d)).map(([digest, len]) => ({ digest, len }));
  const total = rest.reduce((n, c) => n + c.len, 0);
  let done = 0;
  progress(done, total);
  await each(batches(rest, undefined, (c) => c.len), 4, async (list) => {
    signal?.throwIfAborted();
    const got = new Map();
    for (const bytes of await getBlobs(`${url}blobs/get`, list.map((c) => c.digest), signal)) got.set(await sha256hex(bytes), bytes);
    // What it left out or damaged.
    for (const { digest } of list) if (!got.has(digest)) got.set(digest, await fetchOne(digest));
    await transact(['blobs'], 'readwrite', (tx) => {
      for (const { digest } of list) tx.objectStore('blobs').put(got.get(digest).slice(), digest); // a view would bring its whole reply along
    });
    done += list.reduce((n, c) => n + c.len, 0);
    progress(done, total);
  });
  await transact(['releases'], 'readwrite', (tx) => { tx.objectStore('releases').put({ ...row, complete: true }); });
  await drop((r) => r.name === name && r.version === version && r.digest !== id); // a `dev` that this one replaces
}

/** Remove the releases that `gone` picks, and the data no other uses. */
function drop(gone) {
  return transact(['blobs', 'releases'], 'readwrite', (tx) => {
    const blobs = tx.objectStore('blobs'), releases = tx.objectStore('releases');
    const r = releases.getAll();
    r.onsuccess = () => {
      const used = new Set(r.result.filter((x) => !gone(x)).flatMap((x) => x.refs.map(([d]) => d)));
      for (const x of r.result.filter(gone)) {
        releases.delete(x.digest);
        for (const [d] of x.refs) if (!used.has(d)) blobs.delete(d);
      }
    };
  });
}

/** Remove these releases ([{ name, version }]) from this browser, or all of them. */
export const dropReleases = (which) => drop((r) => !which || which.some((w) => w.name === r.name && w.version === r.version));

// ---- secrets ----

export const SECRET_NAME = /^[A-Za-z_][A-Za-z0-9_]{0,63}$/; // as in a {{subimago:NAME}} placeholder

// A saved secret belongs to one release of one server, whatever its version: another release that asks for the same name does not
// get it. `release`: one from remote.release(), or the `release` of a saved secret. Only its server and name count.
const secretKey = (name, release) => (release ? JSON.stringify([release.server, release.name, name]) : name);

/**
 * What `release` may be given: Map(name -> value), sorted by name. Without a release, all that is saved: [{ name, value, release }],
 * where `release` is { server, name }, or null for one saved by name only, which belongs to none and is for the user to assign.
 */
export async function savedSecrets(release) {
  const all = (await readAll('secrets')).map((s) => ({ name: s.secret ?? s.name, value: s.value, release: s.release ?? null }));
  if (!release) return all;
  return new Map(all.filter((s) => s.release?.server === release.server && s.release.name === release.name).map((s) => [s.name, s.value]));
}

export async function saveSecret(name, value, release) {
  if (!SECRET_NAME.test(name)) throw new Error('a name is letters, digits and _, and does not start with a digit');
  if (!value?.length) throw new Error(`${name} has no value`);
  if (!release?.server || !release.name) throw new Error(`say which release ${name} is for`);
  const row = { name: secretKey(name, release), secret: name, release: { server: release.server, name: release.name }, value };
  await transact(['secrets'], 'readwrite', (tx) => { tx.objectStore('secrets').put(row); });
}

/** Without a release: the one saved by name only. */
export const deleteSecret = (name, release) => transact(['secrets'], 'readwrite', (tx) => { tx.objectStore('secrets').delete(secretKey(name, release)); });

/** The value in a file the user picked. */
export async function secretFromFile(file) {
  const bytes = new Uint8Array(await file.arrayBuffer());
  // Editors end a file with a newline that is not part of the value (the CLI does the same).
  return bytes.at(-1) === 10 ? bytes.slice(0, bytes.at(-2) === 13 ? -2 : -1) : bytes;
}
