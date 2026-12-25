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

// ---- making a layer ----

/** `built_on` of a layer that goes on this stack (must match `stack_id` in crates/vfs/src/layer.rs). */
export const stackId = (stack) => sha256hex(new TextEncoder().encode(`subimago-stack 1\n${stack.map((d) => `${d}\n`).join('')}`));

/** The names in a file's {{subimago:NAME}} placeholders, sorted. Throws on a malformed one, as the mount would. */
export function placeholders(bytes) {
  const text = new TextDecoder('latin1').decode(bytes);
  const names = new Set();
  for (let i = text.indexOf('{{subimago:'); i >= 0; i = text.indexOf('{{subimago:', i + 1)) {
    const m = /^\{\{subimago:([A-Za-z_][A-Za-z0-9_]{0,63})\}\}/.exec(text.slice(i, i + 80));
    if (!m) throw new Error('a {{subimago:NAME}} placeholder is malformed (NAME is letters, digits and _)');
    names.add(m[1]);
  }
  return [...names].sort();
}

const CHUNK = 64 * 1024, MAX_TEMPLATE = 1 << 20;
const PLAIN = /[A-Za-z0-9._\-+@,=~/]/;
const escapeName = (s) => Array.from(new TextEncoder().encode(s), (c) => (c < 128 && PLAIN.test(String.fromCharCode(c)) ? String.fromCharCode(c) : `%${c.toString(16).padStart(2, '0')}`)).join('');
const byBytes = (a, b) => compare(new TextEncoder().encode(a), new TextEncoder().encode(b));
// The guest mounts something else here, so a layer's files would never be seen.
const COVERED = ['proc', 'sys', 'dev', 'tmp', 'run'];

/**
 * Make a layer. `items`: { kind: 'file'|'dir'|'link'|'delete', path, mode, bytes, template, target }; `below`: the
 * merged stack it goes on (mergeStack), which says what exists already; `builtOn`: that stack's id.
 * Directories missing on the way to a file are added. Returns { digest, blobs: [{ digest, bytes }], params };
 * the manifest is the last blob. Throws, with a message for a person, on anything that cannot work.
 */
export async function buildLayer(items, below, builtOn) {
  const out = new Map();
  const params = new Set();
  const blobs = new Map();
  if (!items.length) throw new Error('the layer is empty');
  for (const it of items) {
    const path = it.path.trim().replace(/^\/+/, '').replace(/\/+$/, '');
    if (!path || path.split('/').some((c) => !c || c === '.' || c === '..') || path.includes('\0')) throw new Error(`"${it.path}" is not a usable path`);
    if (COVERED.includes(path.split('/')[0])) throw new Error(`/${path}: the guest mounts something else over /${path.split('/')[0]}`);
    if (out.has(path)) throw new Error(`/${path} is there twice`);
    const mode = String(it.mode ?? (it.kind === 'dir' ? '755' : '644'));
    if (!/^[01]?[0-7]{3}$/.test(mode)) throw new Error(`/${path}: "${mode}" is not a mode (such as 644 or 755)`);
    const meta = `${escapeName(path)} ${mode.replace(/^0+(?=.)/, '')} 0 0 0`;
    if (it.kind === 'delete') {
      if (!below.has(path)) throw new Error(`/${path} is not there to delete`);
      out.set(path, `W ${escapeName(path)}`);
    } else if (it.kind === 'dir') out.set(path, `D ${meta}`);
    else if (it.kind === 'link') {
      if (!it.target) throw new Error(`/${path}: the link has no target`);
      out.set(path, `L ${meta.replace(/ \d+ 0 0 0$/, ' 777 0 0 0')} ${escapeName(it.target)}`);
    } else {
      const bytes = it.bytes ?? new Uint8Array(0);
      if (it.template) {
        if (bytes.length > MAX_TEMPLATE) throw new Error(`/${path}: a file with values to fill in can have at most 1 MiB`);
        const names = placeholders(bytes);
        if (!names.length) throw new Error(`/${path}: it has no {{subimago:NAME}} placeholder`);
        names.forEach((n) => params.add(n));
      }
      const refs = [];
      for (let o = 0; o < bytes.length; o += CHUNK) {
        const part = bytes.slice(o, o + CHUNK);
        const digest = await sha256hex(part);
        blobs.set(digest, part);
        refs.push(`${digest}:${part.length}`);
      }
      out.set(path, `${it.template ? 'T' : 'F'} ${meta} ${bytes.length} ${refs.join(',') || '-'}`);
    }
  }
  const made = new Map(items.map((it) => [it.path.trim().replace(/^\/+/, '').replace(/\/+$/, ''), it.kind]));
  for (const [path, kind] of made) {
    if (kind === 'delete') continue;
    for (let p = parentOf(path); p; p = parentOf(p)) {
      const type = made.get(p) ?? below.get(p)?.entry.type;
      if (type === undefined) { if (!out.has(p)) out.set(p, `D ${escapeName(p)} 755 0 0 0`); }
      else if (type !== 'dir') throw new Error(`/${path}: /${p} is not a directory${type === 'link' ? ' but a link: use the path it points to' : ''}`);
    }
  }
  const names = [...params].sort();
  const lines = [...out.keys()].sort(byBytes).map((p) => out.get(p));
  const manifest = new TextEncoder().encode(['subimago-layer 1', `built_on ${builtOn}`, 'sealed 0', ...names.map((n) => `P ${n}`), ...lines, ''].join('\n'));
  const digest = await sha256hex(manifest);
  return { digest, params: names, blobs: [...Array.from(blobs, ([digest, bytes]) => ({ digest, bytes })), { digest, bytes: manifest }] };
}

/** The path as bytes, from the way a manifest writes it. */
const pathBytes = (s) => Uint8Array.from(s.match(/%[0-9a-f]{2}|[^%]/g) ?? [], (c) => (c[0] === '%' ? parseInt(c.slice(1), 16) : c.charCodeAt(0)));
const compare = (x, y) => {
  for (let i = 0; i < Math.min(x.length, y.length); i++) if (x[i] !== y[i]) return x[i] - y[i];
  return x.length - y.length;
};

/** Put the entries and parameters of `extra` (made by buildLayer to go on top of `layer`) into `layer`. Both and the result: { digest, blobs, params }. */
export async function joinLayers(layer, extra) {
  // Works on the lines as they are, so a name that is not UTF-8 survives.
  const lines = (l) => new TextDecoder().decode(l.blobs.find((b) => b.digest === l.digest).bytes).split('\n').filter(Boolean);
  const a = lines(layer), b = lines(extra);
  const split = (list) => [list.slice(3).filter((l) => l.startsWith('P ')), list.slice(3).filter((l) => !l.startsWith('P '))];
  const [pa, ea] = split(a), [pb, eb] = split(b);
  const out = new Map(ea.map((l) => [l.split(' ')[1], l]));
  for (const l of eb) {
    const path = l.split(' ')[1];
    // A folder deleted and made again must not show what the layers below have in it.
    out.set(path, l[0] === 'D' && out.get(path)?.[0] === 'W' ? `O${l.slice(1)}` : l);
  }
  const entries = [...out].map(([p, l]) => [pathBytes(p), l]).sort((x, y) => compare(x[0], y[0])).map((x) => x[1]);
  const params = [...new Set([...pa, ...pb])].sort();
  const bytes = new TextEncoder().encode([...a.slice(0, 3), ...params, ...entries, ''].join('\n'));
  const digest = await sha256hex(bytes);
  const blobs = [...layer.blobs, ...extra.blobs].filter((x) => x.digest !== layer.digest && x.digest !== extra.digest);
  return { digest, params: params.map((p) => p.slice(2)), blobs: [...blobs, { digest, bytes }] };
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
