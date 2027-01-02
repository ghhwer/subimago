// Getting layers from a server. A request costs a round trip however little it carries, and a layer is mostly small
// files, so blobs travel many to a request (POST /blobs/get, crates/server/src/releases.rs).

const BATCH = 2 << 20; // bytes in a request: small enough that progress moves
const AT_ONCE = 4;

/** The blobs' bytes, in order, from a reply that has for each its digest (32 bytes), length (u32, little endian) and bytes. Whoever uses them checks the digests: these are only what the server claims. */
export function unpackBlobs(body) {
  const view = new DataView(body.buffer, body.byteOffset, body.byteLength);
  const out = [];
  for (let at = 0; at < body.length; ) {
    const n = view.getUint32(at + 32, true);
    if (at + 36 + n > body.length) throw new Error('the server sent a malformed reply');
    out.push(body.subarray(at + 36, at + 36 + n));
    at += 36 + n;
  }
  return out;
}

/** Split into groups of about `limit` bytes. */
export function batches(blobs, limit = BATCH, size = (b) => b.bytes.length) {
  const out = [];
  let sum = Infinity;
  for (const b of blobs) {
    if (sum + size(b) > limit) { out.push([]); sum = 0; }
    out.at(-1).push(b);
    sum += size(b) + 36;
  }
  return out;
}

/** Run `work` on every item, `n` at a time. The first failure stops the rest. */
export async function each(items, n, work) {
  const queue = items.values();
  let failed = false;
  await Promise.all(Array.from({ length: n }, async () => {
    for (const it of queue) {
      if (failed) return;
      try { await work(it); } catch (e) { failed = true; throw e; }
    }
  }));
}

/** Blobs by digest, many to a request: their bytes, without those the server left out. Not verified. */
export async function getBlobs(url, digests, signal) {
  const r = await fetch(url, { method: 'POST', body: JSON.stringify(digests), signal });
  if (!r.ok) throw Object.assign(new Error(`the server answered ${r.status}`), { status: r.status });
  return unpackBlobs(new Uint8Array(await r.arrayBuffer()));
}

/**
 * Download `chunks` [{digest, len}] before anything asks for them. `wanted(digest)` says whether one is still needed
 * when its turn comes; `store(bytes)` takes each. Only a head start: when it fails, chunks are fetched as they are needed.
 */
export async function downloadAhead({ url, chunks, wanted, store }) {
  await each(batches(chunks, BATCH, (c) => c.len), AT_ONCE, async (list) => {
    const digests = list.map((c) => c.digest).filter(wanted);
    if (!digests.length) return;
    (await getBlobs(url, digests)).forEach((bytes) => store(bytes));
  });
}
