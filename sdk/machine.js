// A running machine, in a Worker of its own (worker.js, which has the protocol).
import { fetchBytes, pickBuild } from './builds.js';
import { paramsOf } from './store.js';

const enc = new TextEncoder();
const CMDLINE = 'console=ttyS0 panic=-1 rdinit=/init';
/** The same URL for the worker, which has another base than the page. */
const absolute = (url) => new URL(url, globalThis.document?.baseURI ?? globalThis.location?.href).href;

export class Machine {
  #worker;
  #listeners = new Map(); // type -> Set of functions
  #waiting = [];          // answers the worker owes: { type, resolve, reject }

  /**
   * Boot a stack. Resolves once the machine's Worker is started, before the guest says anything: listeners added right
   * then miss nothing.
   *
   * @param {object} o
   * @param {import('./store.js').Store} o.store where the layers' data comes from
   * @param {object} o.stack from store.inspect() or store.readStack()
   * @param {string | URL | ArrayBuffer | Uint8Array} o.kernel
   * @param {string | URL | ArrayBuffer | Uint8Array} o.initramfs the one that mounts the layers
   * @param {string} [o.cmdline]
   * @param {number} [o.memoryMib]
   * @param {number} [o.spaceMib] how much the guest can write
   * @param {number} [o.cores]
   * @param {Record<string, string | Uint8Array>} [o.secrets] by name. The guest gets those its stack asks for, and no other
   * @param {{ url: string, token?: string, allowPrivate?: boolean } | null} [o.relay] without one the guest has no network
   * @param {{ digest: string, blobs: { digest: string, bytes: Uint8Array }[] } | null} [o.draft] a layer to put on top as if the guest had made it: the next commit covers it too
   * @param {boolean} [o.loadAhead] download the layers' data in the background, not only as it is needed
   * @param {boolean} [o.jit]
   * @param {boolean} [o.wide] see pickBuild()
   * @param {boolean} [o.threads] see pickBuild()
   */
  static async boot({ store, stack, kernel, initramfs, cmdline = CMDLINE, memoryMib = 256, spaceMib = 0, cores = 1, secrets = {}, relay = null, draft = null, loadAhead = true, jit = true, wide = false, threads = true }) {
    // A bad layer would otherwise surface as odd errors in the guest.
    const broken = stack.report?.layers.find((l) => !l.usable);
    if (broken || stack.report?.error) throw new Error(`the layer stack is not valid: ${broken ? `layer ${broken.index} is ${broken.status}` : stack.report.error}`);
    const needed = paramsOf(stack.parsed);
    const lacking = needed.filter((n) => !secrets[n]?.length);
    if (lacking.length) throw new Error(`the stack needs a value for ${lacking.join(', ')}`);
    // Templates are completed when the disk is attached, so unlike other files their data has to be there by then.
    const data = await store.templateData(stack.parsed);
    const transfer = [];
    const image = async (from) => {
      if (typeof from !== 'string' && !(from instanceof URL)) return from;
      const bytes = await fetchBytes(from);
      transfer.push(bytes);
      return bytes;
    };
    const [{ wasm, ...build }, kernelBytes, initrd] = await Promise.all([pickBuild({ memoryMib, cores, wide, threads }), image(kernel), image(initramfs)]);
    transfer.push(wasm);
    const net = relay ? { relayUrl: absolute(relay.url), token: relay.token, allowPrivate: !!relay.allowPrivate } : null;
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
        storeUrl: absolute(store.url || './'),
      },
    }, transfer);
    /** Which build it runs on: { file, why, threads }, see pickBuild(). */
    machine.build = build;
    /** The digests it was booted from, base first. */
    machine.stack = [...stack.digests];
    /** The relay it reaches the network through, or null. */
    machine.relay = net?.relayUrl ?? null;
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
    for (const f of [...this.#listeners.get(m.type) ?? []]) f(m);
    if (m.type === 'exit') return this.#abandon('the machine ended');
    if (m.type === 'error') return this.#abandon(m.message);
    const answered = m.type === 'commit-failed' ? 'commit' : m.type;
    const at = this.#waiting.findIndex((w) => w.type === answered);
    if (at < 0) return;
    const [w] = this.#waiting.splice(at, 1);
    if (m.type === 'commit-failed') w.reject(new Error(m.message)); else w.resolve(m);
  }

  #abandon(why) {
    for (const w of this.#waiting.splice(0)) w.reject(new Error(why));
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

  /** Make a layer of everything the guest changed since boot: { digest, blobs }, with a null digest if nothing did. It is
   *  saved nowhere: see Store.upload(). `known`: digests of blobs that need not be returned again. The machine runs on, also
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
