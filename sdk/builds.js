// The three builds of the emulator, and which one a machine gets. `make web` puts them next to this file.
import { hasMemory64 } from './emulator.js';

const FILES = {
  'subimago.wasm': new URL('./subimago.wasm', import.meta.url),       // 32-bit memory, the fastest on one core
  'subimago64.wasm': new URL('./subimago64.wasm', import.meta.url),   // 64-bit memory: 12-20% slower (explicit bounds checks)
  'subimago-mt.wasm': new URL('./subimago-mt.wasm', import.meta.url), // shared memory: several cores at once
};
const BIG = 2048; // MiB of guest RAM from which only the 64-bit build will do

const ONE_CORE = 'The machine gets one core, not the several asked for: ';
// Not a case for fewer cores: the machine is refused.
const TOO_BIG = 'A machine in the browser cannot have both 2 GiB of memory or more and several cores. Pick less memory, or one core.';

/**
 * What stands against several cores on this page for a machine with this much memory, as text to show, or null if nothing
 * does. With 2 GiB or more, booting it fails; otherwise it boots with one core. (The build that several need may still
 * turn out to be missing: see `warning` of pickBuild().)
 */
export function coresWarning({ memoryMib = 256 } = {}) {
  if (memoryMib >= BIG) return TOO_BIG;
  if (globalThis.isSecureContext === false) return `${ONE_CORE}this page cannot share memory between Workers, because it is not on HTTPS or localhost.`;
  if (!globalThis.crossOriginIsolated) {
    return `${ONE_CORE}this page cannot share memory between Workers, because it is not cross-origin isolated. Send it with the headers `
      + "'Cross-Origin-Opener-Policy: same-origin' and 'Cross-Origin-Embedder-Policy: require-corp'; inside a frame, the page around it needs them too.";
  }
  return null;
}

export async function fetchBytes(url) {
  const r = await fetch(url);
  if (!r.ok) throw new Error(`${url}: ${r.status} ${r.statusText}`);
  return r.arrayBuffer();
}

/**
 * The module for a machine: { file, why, threads, wasm }. `threads`: it is the one whose cores run on Workers. Several
 * cores need it; where it cannot be had (the page may not share memory, or that build is not there), the machine has one
 * core, and `warning` says why. It is also written to the console. Several cores with 2 GiB of memory or more is an error.
 * `why`: 'default', 'memory' (it needs this much), 'cores', 'asked' (`wide`), or why a wide one was not given:
 * 'no-memory64' (the engine) or 'not-built'.
 * `wide`: prefer 64-bit memory.
 */
export async function pickBuild({ memoryMib = 256, cores = 1, wide = false } = {}) {
  if (cores > 1 && memoryMib >= BIG) throw new Error(TOO_BIG);
  let warning = cores > 1 ? coresWarning({ memoryMib }) : null;
  if (cores > 1 && !warning) {
    try {
      return { file: 'subimago-mt.wasm', why: 'cores', threads: true, wasm: await fetchBytes(FILES['subimago-mt.wasm']) };
    } catch (e) {
      warning = `${ONE_CORE}subimago-mt.wasm could not be loaded (${e.message}). \`make web\` builds it.`;
    }
  }
  if (warning) console.warn(warning);
  const get = async (file, why) => ({ file, why, threads: false, wasm: await fetchBytes(FILES[file]), ...(warning && { warning }) });
  if (memoryMib >= BIG) {
    if (!hasMemory64()) throw new Error('this browser cannot give a machine 2 GiB of memory or more: pick less');
    return get('subimago64.wasm', 'memory').catch(() => { throw new Error('2 GiB of memory or more needs subimago64.wasm (make web)'); });
  }
  let why = 'default';
  if (wide && !hasMemory64()) why = 'no-memory64';
  else if (wide) {
    try { return await get('subimago64.wasm', 'asked'); } catch { why = 'not-built'; }
  }
  return get('subimago.wasm', why);
}
