// Pure logic for looking at layers: parse manifests, merge a stack the way the VFS does
// (whiteouts, opaque dirs), list directories, and check completeness. No DOM here.
//
// The authoritative validator is the Rust one (Subimago.checkStack). This module trusts nothing
// it cannot verify either, but it only has to be good enough to *display* a stack that Rust
// already accepted; it never decides what may boot.

const dec = new TextDecoder();
const hexOf = (b) => Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');

export async function sha256hex(bytes) {
  return hexOf(new Uint8Array(await crypto.subtle.digest('SHA-256', bytes)));
}

/** Decode the manifest's percent-escaped names ("%" alone is the empty string). */
function unescapeName(s) {
  if (s === '%') return '';
  const bytes = [];
  for (let i = 0; i < s.length; i++) {
    if (s[i] === '%') { bytes.push(parseInt(s.slice(i + 1, i + 3), 16)); i += 2; }
    else bytes.push(s.charCodeAt(i));
  }
  return dec.decode(Uint8Array.from(bytes));
}

const TYPES = { D: 'dir', O: 'opaque', F: 'file', T: 'file', L: 'link', W: 'whiteout' };

/** Parse manifest text. Throws on anything malformed (callers should only pass checked manifests). */
export function parseManifest(text) {
  const lines = text.split('\n');
  if (lines[0] !== 'subimago-layer 1') throw new Error('not a layer manifest');
  const builtOn = lines[1]?.startsWith('built_on ') ? lines[1].slice(9) : '-';
  const entries = [], params = [];
  for (const line of lines.slice(3)) {
    if (!line) continue;
    const f = line.split(' ');
    if (f[0] === 'P') { params.push(f[1]); continue; } // a value its templates need
    const type = TYPES[f[0]];
    if (!type) throw new Error(`bad entry type ${f[0]}`);
    const e = { type, path: unescapeName(f[1]), mode: 0, uid: 0, gid: 0, mtime: 0, size: 0, chunks: [], target: '' };
    if (type !== 'whiteout') {
      e.mode = parseInt(f[2], 8); e.uid = +f[3]; e.gid = +f[4]; e.mtime = +f[5];
    }
    if (type === 'file') {
      e.size = +f[6];
      if (f[0] === 'T') e.template = true; // shown as stored, with its placeholders
      if (f[7] !== '-') e.chunks = f[7].split(',').map((c) => { const [digest, len] = c.split(':'); return { digest, len: +len }; });
    } else if (type === 'link') e.target = unescapeName(f[6]);
    entries.push(e);
  }
  return { builtOn: builtOn === '-' ? null : builtOn, sealed: lines[2] === 'sealed 1', params, entries };
}

const parentOf = (p) => (p.includes('/') ? p.slice(0, p.lastIndexOf('/')) : '');
const nameOf = (p) => p.slice(p.lastIndexOf('/') + 1);

function dropDescendants(map, path) {
  const prefix = path + '/';
  for (const k of map.keys()) if (k.startsWith(prefix)) map.delete(k);
}

/** Apply manifests bottom to top. Returns Map(path -> { entry, layer }) where `layer` is the index that supplied it. */
export function mergeStack(manifests) {
  const map = new Map();
  manifests.forEach((m, layer) => {
    for (const e of m.entries) {
      if (e.type === 'whiteout') {
        if (map.delete(e.path)) dropDescendants(map, e.path);
        continue;
      }
      if (e.type === 'opaque') dropDescendants(map, e.path);
      else if (e.type !== 'dir' || map.get(e.path)?.entry.type !== 'dir') dropDescendants(map, e.path);
      map.set(e.path, { entry: e.type === 'opaque' ? { ...e, type: 'dir' } : e, layer });
    }
  });
  return map;
}

/**
 * What one layer holds, as it is: every entry (including whiteouts, which mean "deleted here"), not merged
 * with anything. A layer lists only what changed, so the directories above its files are usually not in it;
 * those are added as `implicit` directories so the files can be reached.
 */
export function layerView(manifest, layer) {
  const map = new Map();
  for (const e of manifest.entries) map.set(e.path, { entry: e, layer });
  for (const path of [...map.keys()]) {
    for (let p = parentOf(path); p && !map.has(p); p = parentOf(p)) {
      map.set(p, { entry: { type: 'dir', path: p, mode: 0o755, uid: 0, gid: 0, mtime: 0, size: 0, chunks: [], target: '', implicit: true }, layer });
    }
  }
  return map;
}

/** A browsable view: Map(dir path -> sorted children), with `''` the root. Entries without a listed
 *  parent directory are ignored (a stack Rust accepted never has them). */
export function buildIndex(map) {
  const kids = new Map([['', []]]);
  for (const [path, v] of map) if (v.entry.type === 'dir') kids.set(path, []); // every directory first: map order is arbitrary
  for (const path of map.keys()) kids.get(parentOf(path))?.push(path);
  for (const list of kids.values()) {
    list.sort((a, b) => {
      const da = map.get(a)?.entry.type === 'dir', db = map.get(b)?.entry.type === 'dir';
      return da !== db ? (da ? -1 : 1) : nameOf(a).localeCompare(nameOf(b));
    });
  }
  return kids;
}

export function listDir(index, map, dir) {
  return (index.get(dir) ?? []).map((p) => ({ path: p, name: nameOf(p), ...map.get(p) }));
}

/** Case-insensitive substring search over every path; capped. */
export function search(map, query, limit = 200) {
  const q = query.toLowerCase();
  const out = [];
  for (const [path, v] of map) {
    if (path.toLowerCase().includes(q)) {
      out.push({ path, name: nameOf(path), ...v });
      if (out.length >= limit) break;
    }
  }
  return out;
}

/**
 * Fold data checks into a stack report. `bad` maps a chunk digest to 'missing' or 'corrupt'. A layer
 * that references any bad chunk becomes `incomplete`/`corrupt` and, as always, blocks every layer above
 * it: nothing is listed as usable on top of something that is not.
 * `parsed[i]` is the parsed manifest of report.layers[i] (null when it could not be read).
 */
export function applyDataChecks(report, parsed, bad) {
  let blockedBy = null;
  const layers = report.layers.map((l, i) => {
    if (blockedBy !== null) return { ...l, usable: false, status: 'blocked', detail: `needs layer ${blockedBy} below it, which is not usable` };
    if (!l.usable) { blockedBy = i; return l; }
    let missing = 0, corrupt = 0;
    for (const e of parsed[i]?.entries ?? []) for (const c of e.chunks) {
      const s = bad.get(c.digest);
      if (s === 'corrupt') corrupt++; else if (s === 'missing') missing++;
    }
    if (corrupt || missing) {
      blockedBy = i;
      return corrupt
        ? { ...l, usable: false, status: 'corrupt', detail: `${corrupt} data chunk(s) failed verification${missing ? `, ${missing} missing` : ''}` }
        : { ...l, usable: false, status: 'incomplete', detail: `${missing} data chunk(s) are not in the store` };
    }
    return l;
  });
  return { ...report, layers, ok: !report.error && layers.every((l) => l.usable) };
}

export const fmtBytes = (n) => (n < 1024 ? `${n} B` : n < 1 << 20 ? `${(n / 1024).toFixed(1)} KiB` : n < 1 << 30 ? `${(n / (1 << 20)).toFixed(1)} MiB` : `${(n / (1 << 30)).toFixed(2)} GiB`);

export function fmtMode(type, mode) {
  const t = type === 'dir' ? 'd' : type === 'link' ? 'l' : '-';
  const bits = 'rwxrwxrwx';
  return t + Array.from(bits, (c, i) => (mode & (1 << (8 - i)) ? c : '-')).join('');
}

// ---- dependencies: which layers go together ----
//
// A store listing entry has `builtOn` (a hash of the stack it was committed on, or null) and `chain` (that
// stack, base first, or null when it cannot be worked out). A layer with a `builtOn` fits on exactly that
// stack. One without it records no dependency and fits anywhere.

const same = (a, b) => !!a && a.length === b.length && a.every((d, i) => d === b[i]);

export const fitsOn = (layer, stack) => !layer?.builtOn || same(layer.chain, stack);

/** Whether every layer of [base, ...layers] sits on what it was built on. Layers the listing does not know pass. */
export function compatibleStack(stack, listing) {
  const by = new Map(listing.map((l) => [l.digest, l]));
  return stack.every((d, i) => i === 0 || fitsOn(by.get(d), stack.slice(0, i)));
}

/** The layers that can go on top of this stack. */
export const nextLayers = (stack, listing) => listing.filter((l) => !l.base && !l.corrupt && !stack.includes(l.digest) && fitsOn(l, stack));

/** The listing as a forest: `roots` were built on nothing known, `children.get(d)` were built directly on d. */
export function dependencyTree(listing) {
  const children = new Map(), roots = [];
  for (const l of [...listing].sort((a, b) => (a.mtime ?? 0) - (b.mtime ?? 0))) {
    const parent = l.chain?.at(-1);
    if (!parent) roots.push(l);
    else if (children.has(parent)) children.get(parent).push(l);
    else children.set(parent, [l]);
  }
  return { roots, children };
}
