// The three builds of the emulator, and which one a machine gets. `make web` puts them next to this file.
import { Subimago, hasMemory64 } from './emulator.js';

const FILES = {
  'subimago.wasm': new URL('./subimago.wasm', import.meta.url),       // 32-bit memory, the fastest on one core
  'subimago64.wasm': new URL('./subimago64.wasm', import.meta.url),   // 64-bit memory: 12-20% slower (explicit bounds checks)
  'subimago-mt.wasm': new URL('./subimago-mt.wasm', import.meta.url), // shared memory: several cores at once
};
const BIG = 2048; // MiB of guest RAM from which only the 64-bit build will do

export async function fetchBytes(url) {
  const r = await fetch(url);
  if (!r.ok) throw new Error(`${url}: ${r.status} ${r.statusText}`);
  return r.arrayBuffer();
}

/**
 * The module for a machine: { file, why, threads, wasm }. `threads`: its cores run at once; if they cannot (the page may
 * not share memory, or that build is not there), they take turns on one thread, which works but is no faster.
 * `why`: 'default', 'memory' (it needs this much), 'cores', 'asked' (`wide`), or why a wide one was not given:
 * 'no-memory64' (the engine) or 'not-built'.
 * `wide`: prefer 64-bit memory. `threads: false`: always take turns.
 */
export async function pickBuild({ memoryMib = 256, cores = 1, wide = false, threads = true } = {}) {
  const get = async (file, why, atOnce = false) => ({ file, why, threads: atOnce, wasm: await fetchBytes(FILES[file]) });
  if (memoryMib >= BIG) {
    if (!hasMemory64()) throw new Error('this browser cannot give a machine 2 GiB of memory or more: pick less');
    return get('subimago64.wasm', 'memory').catch(() => { throw new Error('2 GiB of memory or more needs subimago64.wasm (make web)'); });
  }
  if (cores > 1 && threads && globalThis.crossOriginIsolated) {
    try { return await get('subimago-mt.wasm', 'cores', true); } catch { /* not built */ }
  }
  let why = 'default';
  if (wide && !hasMemory64()) why = 'no-memory64';
  else if (wide) {
    try { return await get('subimago64.wasm', 'asked'); } catch { why = 'not-built'; }
  }
  return get('subimago.wasm', why);
}

let loading = null;
/** An instance without a machine, for checking layers. */
export function validator() {
  return loading ??= Subimago.load(FILES['subimago.wasm'].href).catch((e) => { loading = null; throw e; });
}
