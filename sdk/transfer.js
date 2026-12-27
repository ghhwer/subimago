// Moving layers to and from a server. A request costs a round trip however little it carries, and a layer is
// mostly small files, so blobs travel many to a request (/blobs and /blobs/get in crates/cli/src/serve.rs).

const BATCH = 2 << 20; // bytes in a request: small enough that progress moves
const AT_ONCE = 4;

/** Blobs [{digest, bytes}] as one body: digest (32 bytes), length (u32, little endian), bytes, for each. */
export function packBlobs(blobs) {
  const out = new Uint8Array(blobs.reduce((n, b) => n + 36 + b.bytes.length, 0));
  const view = new DataView(out.buffer);
  let at = 0;
  for (const { digest, bytes } of blobs) {
    for (let i = 0; i < 32; i++) out[at + i] = parseInt(digest.slice(2 * i, 2 * i + 2), 16);
    view.setUint32(at + 32, bytes.length, true);
    out.set(bytes, at + 36);
    at += 36 + bytes.length;
  }
  return out;
}

/** The blobs' bytes, in order. Whoever uses them checks the digests: these are only what the server claims. */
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

async function send(url, method, body, signal) {
  const r = await fetch(url, { method, body, signal });
  if (!r.ok) throw Object.assign(new Error(`the server answered ${r.status} ${await r.text().then((t) => /Message: ([^<]*)/.exec(t)?.[1] ?? '', () => '')}`.trim()), { status: r.status });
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

/**
 * Upload the layer `digest`, whose manifest is one of `blobs`. `missing(digests)` says which the server lacks;
 * `progress(done, total)` is called with bytes. What arrived stays, so trying again sends only the rest. `url`: where the server is.
 */
export async function uploadLayer({ url = '', digest, blobs, missing, progress = () => {}, signal }) {
  const chunks = blobs.filter((b) => b.digest !== digest), manifest = blobs.find((b) => b.digest === digest);
  let done = 0, total = 0;
  // Asked again afterwards: the server may have dropped, as unused, something it had at first.
  for (let round = 0; ; round++) {
    const need = await missing(chunks.map((b) => b.digest));
    signal?.throwIfAborted();
    const rest = chunks.filter((b) => need.has(b.digest));
    if (!rest.length) break;
    if (round === 3) throw new Error('the server does not keep what it is sent');
    total += rest.reduce((n, b) => n + b.bytes.length, 0);
    progress(done, total);
    const sent = (list) => { done += list.reduce((n, b) => n + b.bytes.length, 0); progress(done, total); };
    try {
      await each(batches(rest), AT_ONCE, async (list) => { await send(`${url}blobs`, 'POST', packBlobs(list), signal); sent(list); });
    } catch (e) {
      if (e.status !== 404) throw e;
      // A server that only takes one blob at a time.
      await each(rest, 6, async (b) => { await send(`${url}blob/${b.digest}`, 'PUT', b.bytes, signal); sent([b]); });
    }
  }
  // The manifest last: the server never holds a layer whose data is not there yet.
  await send(`${url}blob/${digest}`, 'PUT', manifest.bytes, signal);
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
