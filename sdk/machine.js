// A running machine, in a Worker of its own (worker.js, which has the protocol).
import { pickBuild } from './builds.js';
import { Guest } from './guest.js';
import { contents } from './remote.js';

const enc = new TextEncoder();
const dec = new TextDecoder('latin1');
const PROMPT = '\x1b[6n'; // busybox's shell asks where the cursor is
const CMDLINE = 'console=ttyS0 panic=-1 rdinit=/init';
/** The same URL for the worker, which has another base than the page. */
const absolute = (url) => new URL(url, globalThis.document?.baseURI ?? globalThis.location?.href).href;

export class Machine {
  #worker;
  #listeners = new Map(); // type -> Set of functions
  #waiting = [];          // answers the worker owes: { type, resolve, reject }
  #guest = new Guest((frames) => this.#worker.postMessage({ type: 'guest', data: frames }, [frames.buffer]));

  /**
   * Boot a release. Resolves once the machine's Worker is started, before the guest says anything: listeners added right
   * then miss nothing.
   *
   * @param {object} o
   * @param {object} o.release from remote.release()
   * @param {string} [o.cmdline]
   * @param {number} [o.memoryMib]
   * @param {number} [o.spaceMib] how much the guest can write
   * @param {number} [o.cores]
   * @param {Record<string, string | Uint8Array>} [o.secrets] by name: those in `release.secrets`. The guest gets no other
   * @param {boolean | { token?: string, allowPrivate?: boolean, url?: string }} [o.network] off unless asked for: whether the guest
   *   has a network, which goes through the release's server. `token`: if that server wants one. `allowPrivate`: also addresses of the
   *   server's own network, if it lets them (--allow-private). `url`: the relay, if it is not the one of that server
   * @param {boolean} [o.loadAhead] download the release's files in the background, not only as they are needed
   * @param {boolean} [o.jit]
   * @param {boolean} [o.wide] see pickBuild()
   * @param {boolean} [o.threads] see pickBuild()
   */
  static async boot({ release, cmdline = CMDLINE, memoryMib = 256, spaceMib = 0, cores = 1, secrets = {}, network = false, loadAhead = true, jit = true, wide = false, threads = true }) {
    const [{ wasm, ...build }, { url, kernel, initramfs, layers, manifests, chunks, templates, secrets: needed }] = await Promise.all([pickBuild({ memoryMib, cores, wide, threads }), contents(release)]);
    const lacking = needed.filter((n) => !secrets[n]?.length);
    if (lacking.length) throw new Error(`${release.name} needs a value for ${lacking.join(', ')}`);
    const net = network ? { relayUrl: absolute(network.url ?? `${url}relay`), token: network.token, allowPrivate: !!network.allowPrivate } : null;
    const machine = new Machine({
      type: 'start', wasm, threads: build.threads, kernel, initrd: initramfs, net, ramMib: memoryMib, cores, nojit: !jit,
      // The guest has no clock of its own; certificates need a plausible date.
      cmdline: cmdline + (net ? ` subimago.epoch=${Math.floor(Date.now() / 1000)}` : ''),
      fs: {
        base: layers[0], layers: layers.slice(1), spaceMib,
        blobs: [...manifests, ...templates],
        params: Object.fromEntries(needed.map((n) => [n, secrets[n]])),
        ahead: loadAhead ? chunks : undefined,
        serverUrl: absolute(url || './'),
      },
    }, [wasm]);
    /** Which build it runs on: { file, why, threads }, see pickBuild(). */
    machine.build = build;
    /** What it was booted from: { name, version, bytes }. */
    machine.release = { name: release.name, version: release.version, bytes: chunks.reduce((n, c) => n + c.len, 0) };
    /** Where its network goes through, or null if it has none. */
    machine.network = net?.relayUrl ?? null;
    return machine;
  }

  /** Use boot(). */
  constructor(start, transfer) {
    this.#worker = new Worker(new URL('./worker.js', import.meta.url), { type: 'module' });
    this.#worker.onmessage = ({ data }) => this.#receive(data);
    this.#worker.onerror = (e) => this.#receive({ type: 'error', message: e.message || 'the worker failed' });
    this.#worker.postMessage(start, transfer);
  }

  /**
   * Call `listener(message)` for every message of this type; returns a function that ends it.
   * - output { data }: bytes from the console
   * - features { bits, ramMib, jit, jitWhy, cores, threads }: what it runs on, once
   * - status { state, instret, ms, fetchedBytes, jit }
   * - telemetry: figures, while watch(true)
   * - changes { changes }: what changes() returns, too
   * - exit { code, reboot }: the guest ended
   * - error { message }: the machine is of no use any more
   */
  on(type, listener) {
    if (!this.#listeners.has(type)) this.#listeners.set(type, new Set());
    this.#listeners.get(type).add(listener);
    return () => this.#listeners.get(type).delete(listener);
  }

  #receive(m) {
    if (m.type === 'guest') return this.#guest.receive(m.data);
    if (m.type === 'output' && dec.decode(m.data).includes(PROMPT)) this.#guest.shellSeen();
    for (const f of [...this.#listeners.get(m.type) ?? []]) f(m);
    if (m.type === 'exit') return this.#abandon(m.reboot ? 'the machine rebooted' : `the machine powered off (status ${m.code})`);
    if (m.type === 'error') return this.#abandon(m.message);
    const at = this.#waiting.findIndex((w) => w.type === m.type);
    if (at >= 0) this.#waiting.splice(at, 1)[0].resolve(m);
  }

  #abandon(why) {
    for (const w of this.#waiting.splice(0)) w.reject(new Error(why));
    this.#guest.end(why);
  }

  #ask(type) {
    return new Promise((resolve, reject) => {
      this.#waiting.push({ type, resolve, reject });
      this.#worker.postMessage({ type });
    });
  }

  /** Type into the console: a string, or bytes, which are handed over and cannot be used afterwards. */
  write(input) {
    const data = typeof input === 'string' ? enc.encode(input) : input;
    this.#worker.postMessage({ type: 'input', data }, [data.buffer]);
  }

  // ---- commands, terminals and files. All may be asked for right after boot(): they wait until the guest is up. ----

  /**
   * Run a command to its end: a string for the shell, or a program and its arguments. Resolves with
   * { stdout, stderr, exitCode, signal }, whatever the status. Aborting, or `timeoutMs`, ends all it started and rejects.
   * More than `maxOutput` bytes (16 MiB) do so, too: use spawn() for much output.
   * @param {string | string[]} command
   * @param {{ cwd?: string, env?: Record<string, string>, user?: string, input?: string | Uint8Array, signal?: AbortSignal, timeoutMs?: number, maxOutput?: number }} [options]
   *   it runs as root in its home folder unless told otherwise
   */
  exec(command, options) { return this.#guest.exec(command, options); }

  /** Start a program: { stdout, stderr, write(data), endInput(), kill(signal), close(), exited }. Options: cwd, env, user. */
  spawn(args, options) { return this.#guest.spawn(args, options); }

  /** Open a terminal: { on('data', listener), write(data), resize({ cols, rows }), close(), exited }. There can be several.
   *  Options: cols, rows, command (otherwise a login shell), cwd, env, user. */
  terminal(options) { return this.#guest.terminal(options); }

  /** The terminals that are open. */
  get terminals() { return [...this.#guest.terminals]; }

  /** The content of a file: a Uint8Array, or a string with `encoding` ('utf-8'). */
  readFile(path, encoding) { return this.#guest.readFile(path, encoding); }

  /** Write a file: a string or bytes. Programs see the old one or the new one, never a part. Options: mode. */
  writeFile(path, data, options) { return this.#guest.writeFile(path, data, options); }

  /** What is in a folder: [{ name, type: 'file' | 'directory' | 'link' | 'other', mode, size, modified, target? }]. */
  list(path) { return this.#guest.list(path); }

  /** Remove a file, or a folder with all that is in it. */
  remove(path) { return this.#guest.remove(path); }

  /** Make a folder, and those above it. It may exist. */
  mkdir(path) { return this.#guest.mkdir(path); }

  /** What the guest changed on its disk since boot, as [{ kind: 'A' | 'M' | 'D', size, path }]. */
  async changes() { return (await this.#ask('changes')).changes; }

  /** Send `telemetry` twice a second. It costs a little, so only while someone looks. */
  watch(on) { this.#worker.postMessage({ type: 'telemetry', on }); }

  /** Switch it off. What it changed is gone: copy out what is to stay, with readFile(). */
  stop() {
    this.#worker.terminate();
    this.#abandon('the machine was stopped');
  }
}
