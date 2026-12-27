// A running machine, in a Worker of its own (worker.js, which has the protocol).
import { fetchBytes, pickBuild } from './builds.js';
import { Guest } from './guest.js';
import { paramsOf } from './layer-server.js';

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
   * Boot a stack. Resolves once the machine's Worker is started, before the guest says anything: listeners added right
   * then miss nothing.
   *
   * @param {object} o
   * @param {import('./layer-server.js').LayerServer} o.server where the layers' data comes from
   * @param {object} o.stack from server.inspect() or server.readStack()
   * @param {string | URL | ArrayBuffer | Uint8Array} o.kernel
   * @param {string | URL | ArrayBuffer | Uint8Array} o.initramfs the one that mounts the layers
   * @param {string} [o.cmdline]
   * @param {number} [o.memoryMib]
   * @param {number} [o.spaceMib] how much the guest can write
   * @param {number} [o.cores]
   * @param {Record<string, string | Uint8Array>} [o.secrets] by name. The guest gets those its stack asks for, and no other
   * @param {boolean | { token?: string, allowPrivate?: boolean, url?: string }} [o.network] off unless asked for: whether the guest
   *   has a network, which goes through `server`. `token`: if that server wants one. `allowPrivate`: also addresses of the server's own
   *   network, if it lets them (--allow-private). `url`: the relay, if it is not the one of `server`
   * @param {{ digest: string, blobs: { digest: string, bytes: Uint8Array }[] } | null} [o.draft] a layer to put on top as if the guest had made it: the next commit covers it too
   * @param {boolean} [o.loadAhead] download the layers' data in the background, not only as it is needed
   * @param {boolean} [o.jit]
   * @param {boolean} [o.wide] see pickBuild()
   * @param {boolean} [o.threads] see pickBuild()
   */
  static async boot({ server, stack, kernel, initramfs, cmdline = CMDLINE, memoryMib = 256, spaceMib = 0, cores = 1, secrets = {}, network = false, draft = null, loadAhead = true, jit = true, wide = false, threads = true }) {
    // A bad layer would otherwise surface as odd errors in the guest.
    const broken = stack.report?.layers.find((l) => !l.usable);
    if (broken || stack.report?.error) throw new Error(`the layer stack is not valid: ${broken ? `layer ${broken.index} is ${broken.status}` : stack.report.error}`);
    const needed = paramsOf(stack.parsed);
    const lacking = needed.filter((n) => !secrets[n]?.length);
    if (lacking.length) throw new Error(`the stack needs a value for ${lacking.join(', ')}`);
    // Templates are completed when the disk is attached, so unlike other files their data has to be there by then.
    const data = await server.templateData(stack.parsed);
    const transfer = [];
    const load = async (from) => {
      if (typeof from !== 'string' && !(from instanceof URL)) return from;
      const bytes = await fetchBytes(from);
      transfer.push(bytes);
      return bytes;
    };
    const [{ wasm, ...build }, kernelBytes, initrd] = await Promise.all([pickBuild({ memoryMib, cores, wide, threads }), load(kernel), load(initramfs)]);
    transfer.push(wasm);
    const net = network ? { relayUrl: absolute(network.url ?? `${server.url}relay`), token: network.token, allowPrivate: !!network.allowPrivate } : null;
    const chunks = new Map(stack.parsed.flatMap((p) => p.entries.flatMap((e) => e.chunks.map((c) => [c.digest, c]))));
    const machine = new Machine({
      type: 'start', wasm, threads: build.threads, kernel: kernelBytes, initrd, net, ramMib: memoryMib, cores, nojit: !jit,
      // The guest has no clock of its own; certificates need a plausible date.
      cmdline: cmdline + (net ? ` subimago.epoch=${Math.floor(Date.now() / 1000)}` : ''),
      fs: {
        base: stack.digests[0], layers: stack.digests.slice(1), spaceMib, draft: draft?.digest,
        blobs: [...stack.manifests, ...data, ...(draft?.blobs ?? []).map((b) => b.bytes)],
        params: Object.fromEntries(needed.map((n) => [n, secrets[n]])),
        ahead: loadAhead ? [...chunks.values()] : undefined,
        serverUrl: absolute(server.url || './'),
      },
    }, transfer);
    /** Which build it runs on: { file, why, threads }, see pickBuild(). */
    machine.build = build;
    /** The digests it was booted from, base first. */
    machine.stack = [...stack.digests];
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
   * - commit { digest, blobs }, commit-failed { message }, changes { changes }: what the calls below return, too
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
    const answered = m.type === 'commit-failed' ? 'commit' : m.type;
    const at = this.#waiting.findIndex((w) => w.type === answered);
    if (at < 0) return;
    const [w] = this.#waiting.splice(at, 1);
    if (m.type === 'commit-failed') w.reject(new Error(m.message)); else w.resolve(m);
  }

  #abandon(why) {
    for (const w of this.#waiting.splice(0)) w.reject(new Error(why));
    this.#guest.end(why);
  }

  #ask(type, more) {
    return new Promise((resolve, reject) => {
      this.#waiting.push({ type, resolve, reject });
      this.#worker.postMessage({ type, ...more });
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

  /** Make a layer of everything the guest changed since boot: { digest, blobs }, with a null digest if nothing did. It is
   *  saved nowhere: it is up to the app. `known`: digests of blobs that need not be returned again. The machine runs on, also
   *  when this is refused because a secret would end up in the layer. */
  async commit({ known = [] } = {}) {
    const { digest, blobs } = await this.#ask('commit', { known });
    return { digest, blobs };
  }

  /** What commit() would save, as [{ kind: 'A' | 'M' | 'D', size, path }]. */
  async changes() { return (await this.#ask('changes')).changes; }

  /** Send `telemetry` twice a second. It costs a little, so only while someone looks. */
  watch(on) { this.#worker.postMessage({ type: 'telemetry', on }); }

  /** Switch it off. What it changed is gone unless it was committed. */
  stop() {
    this.#worker.terminate();
    this.#abandon('the machine was stopped');
  }
}
