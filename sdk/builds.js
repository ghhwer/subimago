// The four builds of the emulator, and which one a machine gets. `make web` puts them next to this file.
import { hasMemory64 } from './emulator.js';

const FILES = {
  'subimago.wasm': new URL('./subimago.wasm', import.meta.url),       // 32-bit memory, the fastest on one core
  'subimago64.wasm': new URL('./subimago64.wasm', import.meta.url),   // 64-bit memory: 12-20% slower (explicit bounds checks)
  'subimago-mt.wasm': new URL('./subimago-mt.wasm', import.meta.url), // shared memory: several cores at once
  'subimago-mt64.wasm': new URL('./subimago-mt64.wasm', import.meta.url), // both: 64-bit and shared
};
const BIG = 2048; // MiB of guest RAM from which only the 64-bit build will do

const NO_CORES = 'A machine cannot have several cores on this page, because it cannot share memory between Workers: ';

/**
 * Why a machine cannot have several cores on this page, as text to show, or null if it can. Booting one fails then, with
 * this as the message.
 */
export function coresProblem() {
  if (globalThis.isSecureContext === false) return `${NO_CORES}it is not on HTTPS or localhost.`;
  if (!globalThis.crossOriginIsolated) {
    return `${NO_CORES}it is not cross-origin isolated. Send it with the headers 'Cross-Origin-Opener-Policy: same-origin' and `
      + "'Cross-Origin-Embedder-Policy: require-corp'; inside a frame, the page around it needs them too.";
  }
  return null;
}

export async function fetchBytes(url) {
  const r = await fetch(url);
  if (!r.ok) throw new Error(`${url}: ${r.status} ${r.statusText}`);
  return r.arrayBuffer();
}

/**
 * The module for a machine: { file, why, threads, wide, wasm }. `threads`: its cores run on Workers, as several do.
 * `wide`: it has 64-bit memory. `why`: 'default', 'memory' (it needs this much), 'cores', 'asked' (`wide` was), or why a
 * wide one was not given: 'no-memory64' (the engine) or 'not-built'. It never gives a machine less than it asks for: what
 * cannot be had is an error.
 * `wide`: prefer 64-bit memory.
 */
export async function pickBuild({ memoryMib = 256, cores = 1, wide = false } = {}) {
  const several = cores > 1;
  const problem = several ? coresProblem() : null;
  if (problem) throw new Error(problem);
  const get = async (file, why) => ({ file, why, threads: several, wide: file.endsWith('64.wasm'), wasm: await fetchBytes(FILES[file]) });
  const narrow = several ? 'subimago-mt.wasm' : 'subimago.wasm', broad = several ? 'subimago-mt64.wasm' : 'subimago64.wasm';
  const missing = (file) => (e) => { throw new Error(`${file} could not be loaded (${e.message}): \`make web\` builds it`); };
  if (memoryMib >= BIG) {
    if (!hasMemory64()) throw new Error('this browser cannot give a machine 2 GiB of memory or more: pick less');
    return get(broad, 'memory').catch(missing(broad));
  }
  let why = several ? 'cores' : 'default';
  if (wide && !hasMemory64()) why = 'no-memory64';
  else if (wide) {
    try { return await get(broad, 'asked'); } catch { why = 'not-built'; }
  }
  return get(narrow, why).catch(several ? missing(narrow) : (e) => { throw e; });
}
