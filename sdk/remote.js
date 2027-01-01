// A `subimago-server`: the releases that were pushed to it (docs/RELEASES.md). It is trusted to say which release a name stands
// for, and with nothing else: all a release is made of is checked against its digest, and copies kept in this browser are used first.
import { parseManifest, sha256hex } from './layers.js';
import { keepRelease, keptBlobs } from './local.js';

const FORMAT = 'subimago-release 1';
const DIGEST = /^[0-9a-f]{64}$/;
const VERSION = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;

/** Read the text of a release, as crates/store/src/release.rs writes it. Throws on anything else. */
export function parseRelease(text) {
  const [format, ...lines] = text.split('\n');
  if (format !== FORMAT) throw new Error(/^subimago-release /.test(format) ? 'the release is of another format: update the SDK, or push it with a newer `subimago`' : 'the server did not send a release');
  const out = { layers: [], data: [], secrets: [] };
  const file = (v) => { const [digest, bytes] = v.split(' '); return { digest, bytes: Number(bytes) }; };
  if (lines.pop() !== '') throw new Error('the release is cut short');
  for (const line of lines) {
    const at = line.indexOf(' '), what = line.slice(0, at), v = line.slice(at + 1);
    if (what === 'layer') out.layers.push(v);
    else if (what === 'data') out.data.push(v);
    else if (what === 'secret') out.secrets.push(v);
    else if (['name', 'version'].includes(what) && !(what in out)) out[what] = v;
    else if (['kernel', 'initramfs'].includes(what) && !(what in out)) out[what] = file(v);
    else throw new Error(`the release has a line that is not understood: ${line.slice(0, 80)}`);
  }
  const files = [out.kernel, out.initramfs];
  if (!out.name || !out.version || !out.layers.length || !files.every((f) => f && DIGEST.test(f.digest) && Number.isSafeInteger(f.bytes)) || !out.layers.every((d) => DIGEST.test(d))) throw new Error('the release is not complete');
  return out;
}

/** What the SDK knows of a Release and an app need not. */
const inside = new WeakMap();

class Release {
  constructor(url, digest, parsed) {
    this.name = parsed.name;
    this.version = parsed.version;
    /** The names of the secrets that Machine.boot() must be given for it. */
    this.secrets = parsed.secrets;
    /** The folders whose files belong to the user, not to the release. */
    this.data = parsed.data;
    /** The server it is from, as an absolute URL. */
    this.server = new URL(url || './', globalThis.document?.baseURI ?? globalThis.location?.href).href;
    Object.freeze(this);
    inside.set(this, { url, digest, parsed });
  }

  /**
   * Download all of it into this browser, so that it boots without waiting. `progress(done, total)` is called with bytes. What
   * arrived stays when this is interrupted, and another version of the release needs only what is new in it.
   */
  async keep({ progress, signal } = {}) {
    const { url, digest, parsed } = inside.get(this);
    await keepRelease({ digest, ...parsed }, { url, progress, signal });
  }
}

/** A file of a release, right or not at all. */
async function get(url, digest) {
  const copy = (await keptBlobs([digest])).get(digest);
  if (copy && (await sha256hex(copy)) === digest) return copy;
  const r = await fetch(`${url}blob/${digest}`);
  if (!r.ok) throw new Error(`a file of the release is missing on the server (${digest.slice(0, 12)}…: ${r.status}). Pushing the release again repairs it`);
  const bytes = new Uint8Array(await r.arrayBuffer());
  if ((await sha256hex(bytes)) !== digest) throw new Error(`a file of the release is damaged on the server (${digest.slice(0, 12)}…). Pushing the release again repairs it`);
  return bytes;
}

/** What a machine starts from: { url, kernel, initramfs, layers, manifests, chunks, templates, secrets }, all of it checked. */
export async function contents(release) {
  const known = inside.get(release);
  if (!known) throw new Error('boot() needs a release: `await remote.release("acme/python")`');
  const { url, parsed } = known;
  const [kernel, initramfs, ...manifests] = await Promise.all([parsed.kernel.digest, parsed.initramfs.digest, ...parsed.layers].map((d) => get(url, d)));
  const dec = new TextDecoder(), layers = manifests.map((m) => parseManifest(dec.decode(m)));
  const entries = layers.flatMap((l) => l.entries);
  // Templates are completed when the disk is attached, so unlike other files their data has to be there by then.
  const filled = [...new Set(entries.filter((e) => e.template).flatMap((e) => e.chunks.map((c) => c.digest)))];
  return {
    url, kernel, initramfs, layers: parsed.layers, manifests,
    chunks: [...new Map(entries.flatMap((e) => e.chunks.map((c) => [c.digest, c]))).values()],
    templates: await Promise.all(filled.map((d) => get(url, d))),
    secrets: [...new Set(layers.flatMap((l) => l.params))].sort(),
  };
}

export class Remote {
  /** `url`: the address of a `subimago-server`. A relative one is relative to the page. */
  constructor(url = '') {
    this.url = url && !url.endsWith('/') ? `${url}/` : url;
  }

  async #ask(path) {
    const r = await fetch(this.url + path);
    if (!r.ok) throw Object.assign(new Error((await r.text()).trim().slice(0, 500) || `${path}: ${r.status}`), { status: r.status });
    return r;
  }

  /** What it has: [{ name, versions, dev }], with the newest version first. `dev`: whether there is an unfinished one, `NAME@dev`. */
  async releases() { return (await this.#ask('releases')).json(); }

  /** A release, for Machine.boot(): the newest version of `acme/python`, or the one asked for: `acme/python@0.1.0`, `acme/python@dev`. */
  async release(which) {
    const [name, version, ...more] = String(which).split('@');
    const parts = name.split('/');
    if (more.length || parts.length !== 2 || !parts.every((p) => /^[a-z][a-z0-9._-]*$/.test(p)) || (version !== undefined && version !== 'dev' && !VERSION.test(version))) {
      throw new Error(`${JSON.stringify(which)} is not a release: write acme/python, or acme/python@0.1.0`);
    }
    const text = await (await this.#ask(`releases/${name}${version ? `/${version}` : ''}`)).text();
    const parsed = parseRelease(text);
    if (parsed.name !== name || (version ? parsed.version !== version : parsed.version === 'dev')) throw new Error(`the server sent ${parsed.name}@${parsed.version} for ${which}`);
    return new Release(this.url, await sha256hex(new TextEncoder().encode(text)), parsed);
  }
}
