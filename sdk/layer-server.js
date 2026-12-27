// A server that has layers (docs/STORAGE.md; the dev one is scripts/serve.py). It is not trusted: what it sends is
// checked against its digest, and copies kept in this browser are used first.
import { applyDataChecks, parseManifest, sha256hex } from './layers.js';
import { keepLayers, keptBlobs, keptDigests } from './local.js';
import { each, uploadLayer } from './transfer.js';
import { validator } from './builds.js';

const dec = new TextDecoder();

/** The names of the secrets these parsed manifests ask for, sorted. */
export const paramsOf = (parsed) => [...new Set(parsed.flatMap((p) => p?.params ?? []))].sort();

export class LayerServer {
  /** `url`: what blob/, layers, have and the others are under. A relative one is relative to the page. */
  constructor(url = '') {
    this.url = url && !url.endsWith('/') ? `${url}/` : url;
  }

  blobUrl(digest) { return `${this.url}blob/${digest}`; }

  async #json(path, options) {
    const r = await fetch(this.url + path, options);
    const reply = await r.json().catch(() => ({}));
    if (!r.ok) throw Object.assign(new Error(reply.error ?? `${path}: ${r.status}`), { status: r.status });
    return reply;
  }

  /** What can be booted: { kernels, initramfs, bases }. */
  bootable() { return this.#json('bootable'); }
  /** The layers it holds, each with the stack it was built on (`chain`) and what it is called there (`names`). */
  layers() { return this.#json('layers'); }
  /** Delete a layer, and the data nothing else uses. */
  remove(digest) { return this.#json(`layers/${digest}`, { method: 'DELETE' }); }
  /** Call a layer `name`. If another was called that, it no longer is. */
  setName(name, digest) { return this.#json(`names/${encodeURIComponent(name)}`, { method: 'PUT', body: JSON.stringify({ digest }) }); }
  removeName(name) { return this.#json(`names/${encodeURIComponent(name)}`, { method: 'DELETE' }); }

  /** Data that belongs to no layer: { blobs, bytes, recent }. */
  unused() { return this.#json('unused'); }
  prune() { return this.#json('unused', { method: 'DELETE' }); }

  /** Which of these digests it lacks, as a Set. */
  async missing(digests) {
    return new Set(digests.length ? await this.#json('have', { method: 'POST', body: JSON.stringify(digests) }) : []);
  }

  /** A blob: { status: 'ok' | 'missing' | 'corrupt', bytes? }. A damaged or swapped one is reported, never returned.
   *  A good copy in this browser saves the download; `fresh` asks the server all the same. */
  async get(digest, { fresh = false } = {}) {
    const copy = fresh ? null : (await keptBlobs([digest])).get(digest);
    if (copy && (await sha256hex(copy)) === digest) return { status: 'ok', bytes: copy };
    let res;
    try { res = await fetch(this.blobUrl(digest)); } catch { return { status: 'missing' }; }
    if (!res.ok) return { status: 'missing' };
    const bytes = new Uint8Array(await res.arrayBuffer());
    return (await sha256hex(bytes)) === digest ? { status: 'ok', bytes } : { status: 'corrupt' };
  }

  /** Download these blobs from the server and check them. Returns Map(digest -> 'missing' | 'corrupt') of the bad ones. */
  async verify(digests, { progress = () => {} } = {}) {
    const bad = new Map();
    let done = 0;
    await each(digests, 8, async (d) => {
      const { status } = await this.get(d, { fresh: true });
      if (status !== 'ok') bad.set(d, status);
      progress(++done, digests.length);
    });
    return bad;
  }

  /** Save a layer: { digest, blobs: [{ digest, bytes }] }, the manifest among the blobs. Sends only what the server lacks. */
  upload({ digest, blobs }, { progress, signal } = {}) {
    return uploadLayer({ url: this.url, digest, blobs, missing: (d) => this.missing(d), progress, signal });
  }

  /** Keep a stack in this browser. */
  keep(digests, { progress, signal } = {}) { return keepLayers(digests, { url: this.url, progress, signal }); }

  /** The manifests of a stack, base first: { digests, manifests, parsed }. Fails at the first layer that is missing or
   *  damaged (`layer` and `status` on the error). Says nothing about whether the layers fit together: see inspect(). */
  async readStack(digests) {
    const got = await Promise.all(digests.map((d) => this.get(d)));
    const layer = got.findIndex((g) => !g.bytes);
    if (layer >= 0) throw Object.assign(new Error(`layer ${layer} is ${got[layer].status}`), { layer, status: got[layer].status });
    const manifests = got.map((g) => g.bytes);
    return { digests, manifests, parsed: manifests.map((m) => parseManifest(dec.decode(m))) };
  }

  /**
   * Look at a stack, good or bad: { digests, manifests, report, parsed, readable, dataError }. A layer is usable only if
   * it is intact and everything below it is. The Rust validator decides about manifests; the presence of the data is added
   * here. `parsed` holds null for a layer that is not usable, `readable` only for one whose manifest is not.
   * `bad`: Map(digest -> 'missing' | 'corrupt') of data known to be bad (from verify()); what is missing is brought up to
   * date in it. `dataError`: why the data could not be checked, if so.
   */
  async inspect(digests, { bad = new Map() } = {}) {
    const got = await Promise.all(digests.map((d) => this.get(d)));
    const check = await validator();
    got.forEach((g) => g.bytes && check.putBlob(g.bytes));
    let report = check.checkStack(digests[0], digests.slice(1));
    // The wasm only sees "not there"; we know whether it was absent or damaged.
    report.layers.forEach((l, i) => { if (l.status === 'missing' && got[i].status === 'corrupt') Object.assign(l, { status: 'corrupt', detail: 'manifest does not match its digest' }); });
    const readable = report.layers.map((l, i) => {
      if (!l.usable) return null;
      try { return parseManifest(dec.decode(got[i].bytes)); } catch (e) { Object.assign(l, { usable: false, status: 'invalid', detail: String(e.message) }); return null; }
    });
    let dataError = null;
    if (report.layers.every((l) => l.usable)) {
      try {
        const kept = await keptDigests();
        const gone = await this.missing(report.chunks.filter((d) => !kept.has(d)));
        for (const [d, s] of bad) if (s === 'missing') bad.delete(d); // presence is checked every time
        for (const d of gone) bad.set(d, 'missing');
      } catch (e) { dataError = e; }
    }
    report = applyDataChecks(report, readable, bad);
    return { digests, manifests: got.map((g) => g.bytes), report, parsed: readable.map((p, i) => (report.layers[i].usable ? p : null)), readable, dataError };
  }

  /** The data of the templates in these parsed manifests, which has to be there when a disk is attached. */
  async templateData(parsed) {
    const digests = [...new Set(parsed.flatMap((p) => p.entries.filter((e) => e.template).flatMap((e) => e.chunks.map((c) => c.digest))))];
    const data = await Promise.all(digests.map((d) => this.get(d)));
    if (data.some((d) => !d.bytes)) throw new Error('the data of a template is missing or damaged');
    return data.map((d) => d.bytes);
  }
}

/** Throws unless `layer` ({ digest, blobs }) is one that can be mounted on `stack` (from readStack or inspect). */
export async function checkLayer(stack, layer) {
  const check = await validator();
  stack.manifests.forEach((m) => check.putBlob(m));
  check.putBlob(layer.blobs.find((b) => b.digest === layer.digest).bytes);
  const report = check.checkStack(stack.digests[0], [...stack.digests.slice(1), layer.digest]);
  if (!report.ok) throw new Error(report.error ?? report.layers.find((l) => !l.usable).detail);
}
