// Layers, as far as the SDK has to know them: which data they need. The emulator, which mounts them, decides whether they are valid.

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
