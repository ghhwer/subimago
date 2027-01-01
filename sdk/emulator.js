// JS wrapper around subimago.wasm's C ABI. Works in a page, a Worker, or Node.

/**
 * Whether this engine can run the 64-bit-memory build (wasm64 / memory64: >4 GiB of guest RAM).
 * The module is a tiny one declaring a 64-bit memory.
 */
/** The clock the module imports, in milliseconds. All Workers of a page count from the same moment. */
export const clock_ms = () => performance.timeOrigin + performance.now();

export const hasMemory64 = () => WebAssembly.validate(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0, 5, 3, 1, 4, 1]));

// The module's ABI is 64-bit integers throughout (identical for the wasm32 and wasm64 builds), which
// JS sees as BigInt. This presents plain numbers instead (a plain object: module exports are frozen); only values that really need 64 bits
// (guest registers) stay BigInt.
const RAW64 = new Set(['sm_pc', 'sm_reg']);
function adapt(exports) {
  const x = {};
  for (const [k, v] of Object.entries(exports)) {
    if (typeof v !== 'function' || !k.startsWith('sm_')) {
      x[k] = v;
      continue;
    }
    x[k] = (...a) => {
      const r = v(...a.map((n) => (typeof n === 'number' ? BigInt(n) : n)));
      return typeof r === 'bigint' && !RAW64.has(k) ? Number(r) : r;
    };
  }
  return x;
}

// The order of the totals `sm_stats` returns (crates/web/src/lib.rs).
const STAT_NAMES = ['jitEntries', 'jitInstr', 'decodes', 'flushes', 'tlbMisses', 'exceptions', 'interrupts',
  'blocksLive', 'blocksCompiled', 'blockCacheBytes', 'p9Requests', 'p9ReadBytes', 'p9WriteBytes', 'p9Waits', 'storeBlobs', 'storeBytes'];

// Can this host run `return_call`? (A function that tail-calls itself, validated, never run.)
export const TAIL_CALLS = (() => {
  try {
    return WebAssembly.validate(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 0x60, 0, 0, 3, 2, 1, 0, 10, 6, 1, 4, 0, 0x12, 0, 0x0b]));
  } catch {
    return false;
  }
})();

const STOP = ['budget', 'idle', 'exit', 'reboot', 'sleep', 'fetch'];
/** `time` ticks per millisecond (the guest's timebase is 10 MHz). */
export const TICKS_PER_MS = 10_000;
const enc = new TextEncoder();
const dec = new TextDecoder();
const hex = (b) => Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');
const unhex = (s) => Uint8Array.from(s.match(/../g) ?? [], (h) => parseInt(h, 16));

export class Subimago {
  /**
   * The module shares its memory between Workers, so the memory is made here, and the module is kept for the other cores
   * (cores.js). In a browser that takes a cross-origin isolated page.
   * @param {BufferSource | WebAssembly.Module | Response | string} source wasm bytes, a compiled module, a fetch Response, or a URL
   */
  static async load(source) {
    let bytes = source;
    if (typeof source === 'string') bytes = await fetch(source);
    if (typeof Response !== 'undefined' && bytes instanceof Response) bytes = await bytes.arrayBuffer();
    const module = bytes instanceof WebAssembly.Module ? bytes : await WebAssembly.compile(bytes);
    // The maximum is the module's: 4 GiB, or 16 GiB with 64-bit addresses. Which it has shows when one is refused.
    let memory = new WebAssembly.Memory({ initial: 256, maximum: 65536, shared: true }), instance;
    try {
      instance = await WebAssembly.instantiate(module, { env: { clock_ms, memory } });
    } catch (e) {
      if (!(e instanceof WebAssembly.LinkError)) throw e;
      memory = new WebAssembly.Memory({ address: 'i64', initial: 256n, maximum: 262144n, shared: true });
      instance = await WebAssembly.instantiate(module, { env: { clock_ms, memory } });
    }
    const sm = new Subimago(instance.exports, memory);
    sm.module = module;
    instance.exports.__wasm_init_tls(sm.tlsBlock());
    return sm;
  }

  /** An address as the module takes it: a BigInt, or an i32, which is negative above 2 GiB. */
  address(n) { return this.bits === 64 ? BigInt(n) : n | 0; }

  /** Memory for the thread-local storage of an instance, this one's or a core's. */
  tlsBlock() {
    const size = Number(this.raw.__tls_size.value), align = Number(this.raw.__tls_align.value);
    return this.address(Math.ceil(this.x.sm_alloc(size + align) / align) * align);
  }

  constructor(exports, memory) {
    this.raw = { ...exports, memory }; // untouched exports (the function table, helpers other modules import), and the memory
    this.x = adapt(this.raw);
    this.jit = null;
  }

  /** Pointer width of this build: 32 (wasm32) or 64 (wasm64). */
  get bits() { return this.x.sm_ptr_bits(); }

  /**
   * Turn on the block JIT: hot blocks are compiled to wasm by the emulator and installed here
   * between run() slices. Returns false when the host cannot (no exported function table).
   */
  enableJit() {
    const t = this.raw.__indirect_function_table;
    if (!t || !this.raw.sm_jit_slots) return false;
    // wasm64 builds have a 64-bit table (table64): its indices are BigInt in the JS API.
    const wide = typeof t.length === 'bigint';
    const ix = (n) => (wide ? BigInt(n) : n);
    const base = Number(t.grow(ix(this.x.sm_jit_slots())));
    // Compiled blocks that tail-call each other need the host's tail-call support.
    const chain = !!this.raw.sm_jit_lookup && TAIL_CALLS && !this._noChain;
    this._check(this.x.sm_jit_enable(base, chain ? 1 : 0));
    this.jit = { table: t, base, ix, installed: 0, bytes: 0, installMs: 0, chain };
    this._env = { env: { memory: this.raw.memory, ld: this.raw.sm_jit_ld, st: this.raw.sm_jit_st, fp: this.raw.sm_jit_fp, step: this.raw.sm_jit_step, lookup: this.raw.sm_jit_lookup, table: t } };
    return true;
  }

  _jitInstall() {
    const n = this.x.sm_jit_outbox_len();
    if (!n) return;
    const p = this.x.sm_jit_outbox_ptr();
    const box = this.mem.slice(p, p + n); // copy: instantiating can't move it, but be safe
    const dv = new DataView(box.buffer, box.byteOffset, box.byteLength);
    for (let o = 0; o < n; ) {
      const idx = dv.getUint32(o, true);
      const len = dv.getUint32(o + 4, true);
      const mod = new WebAssembly.Module(box.subarray(o + 8, o + 8 + len));
      const inst = new WebAssembly.Instance(mod, this._env);
      this.jit.table.set(this.jit.ix(this.jit.base + idx), inst.exports.f);
      this.jit.installed++;
      this.jit.bytes += len;
      o += 8 + len;
    }
    this.x.sm_jit_ack();
  }

  get mem() {
    return new Uint8Array(this.x.memory.buffer); // re-read: wasm memory can grow and detach old views
  }

  /** Copy `data` into freshly allocated wasm memory, run `fn(ptr, len)`, free. */
  _with(data, fn) {
    const len = data.length;
    const ptr = this.x.sm_alloc(len);
    try {
      this.mem.set(data, ptr);
      return fn(ptr, len);
    } finally {
      this.x.sm_free(ptr, len);
    }
  }

  _error() {
    const n = this.x.sm_error_len();
    return dec.decode(this.mem.slice(this.x.sm_error_ptr(), this.x.sm_error_ptr() + n)); // a copy: shared memory cannot be decoded
  }

  _check(rc) {
    if (rc < 0) throw new Error(this._error() || 'subimago error');
    return rc;
  }

  /**
   * @param {{ramMib?: number, firmware?: boolean, fastForward?: boolean, cores?: number}} [o]
   *   firmware: answer PSCI calls, as Linux needs. fastForward: the guest's time is counted in instructions, and idle time is
   *   skipped instantly (tests); false: it is the real time, run() returns 'sleep' and the host waits sleepTicks / TICKS_PER_MS milliseconds.
   *   cores: how many cores the guest sees (1 to 16). Several need a Worker each (cores.js).
   */
  create({ ramMib = 256, firmware = true, fastForward = true, cores = 1 } = {}) {
    if (cores > 1) this._check(this.x.sm_create_smp(ramMib, firmware ? 1 : 0, fastForward ? 1 : 0, cores));
    else this._check(this.x.sm_create(ramMib, firmware ? 1 : 0, fastForward ? 1 : 0));
    return this;
  }

  /**
   * Give the guest a network card (call after create, before bootLinux). What it asks of the outside
   * world comes out of netTake() after each run(); net.js carries that out through a server.
   * `allowPrivate`: let the guest ask for loopback and LAN addresses.
   */
  attachNet({ allowPrivate = false } = {}) {
    const seed = crypto.getRandomValues(new BigUint64Array(1))[0];
    this._check(this.x.sm_net_attach(allowPrivate ? 1 : 0, seed));
  }

  /** Pending network requests as relay-protocol frames (empty if none). */
  netTake() {
    return this.x.sm_net_take() ? this._ret() : new Uint8Array(0);
  }

  /** Hand results back, as relay-protocol frames. */
  netDeliver(frames) {
    this._with(frames, (p, l) => this._check(this.x.sm_net_deliver(p, l)));
  }

  /** Let the host open streams to the guest's agent (call after create, before bootLinux). sdk/guest.js speaks the frames. */
  attachVsock() { this._check(this.x.sm_vsock_attach()); }

  /** Frames from the guest's streams (empty if none). */
  vsockTake() {
    return this.x.sm_vsock_take() ? this._ret() : new Uint8Array(0);
  }

  vsockDeliver(frames) {
    this._with(frames, (p, l) => this._check(this.x.sm_vsock_deliver(p, l)));
  }

  /** Seed the guest's random pool (call before bootLinux): without it anything using TLS hangs. */
  seedRng(bytes = crypto.getRandomValues(new Uint8Array(64))) {
    this._with(bytes, (p, l) => this.x.sm_seed_rng(p, l));
  }

  /** Boot a Linux Image (+ optional initramfs). Throws with the machine's message on failure. */
  bootLinux(kernel, initrd, cmdline) {
    this._with(kernel, (kp, kl) =>
      this._with(initrd ?? new Uint8Array(0), (ip, il) =>
        this._with(enc.encode(cmdline), (cp, cl) => this._check(this.x.sm_boot_linux(kp, kl, ip, il, cp, cl)))));
  }

  /** Load a flat binary at the start of RAM and start there. */
  loadFlat(bytes) {
    this._with(bytes, (p, l) => this._check(this.x.sm_load_flat(p, l)));
  }

  /** Run up to `budget` instructions: 'budget' | 'idle' | 'exit' | 'reboot'. */
  run(budget) {
    const r = STOP[this._check(this.x.sm_run(budget))];
    if (this.jit) {
      const t = performance.now();
      this._jitInstall();
      this.jit.installMs += performance.now() - t;
    }
    return r;
  }

  /** Running totals from the emulator, by name (see STAT_NAMES). */
  stats() {
    const n = this.x.sm_stats();
    if (!n) return null;
    const v = new DataView(this.mem.buffer, this.mem.byteOffset + this.x.sm_ret_ptr(), n * 8);
    return Object.fromEntries(STAT_NAMES.map((k, i) => [k, Number(v.getBigUint64(i * 8, true))]));
  }

  /** The guest's RAM as 32-bit words. Valid only until the module next runs (memory may grow). */
  ramWords() {
    const len = this.x.sm_ram_len();
    return len ? new Uint32Array(this.raw.memory.buffer, this.x.sm_ram_ptr(), len / 4) : null;
  }

  pushInput(bytes) {
    if (typeof bytes === 'string') bytes = enc.encode(bytes);
    if (bytes.length) this._with(bytes, (p, l) => this.x.sm_push_input(p, l));
  }

  /** Console bytes produced since the last call. */
  takeOutput() {
    const n = this.x.sm_output_len();
    if (!n) return new Uint8Array(0);
    const p = this.x.sm_output_ptr();
    const out = this.mem.slice(p, p + n);
    this.x.sm_output_clear();
    return out;
  }

  /** After run() returned 'sleep': how many ticks until the guest's next timer. */
  get sleepTicks() { return Number(this.x.sm_sleep_ticks()); }

  /** With fastForward, tell the guest `ticks` of time passed while the host waited all the same (for the network). */
  skipTime(ticks) { this.x.sm_skip_time(BigInt(Math.max(0, Math.floor(ticks)))); }

  _ret() {
    const p = this.x.sm_ret_ptr();
    return this.mem.slice(p, p + this.x.sm_ret_len());
  }

  /** Add a blob (layer manifest or chunk) to the module's store; returns its sha-256 as hex. */
  putBlob(bytes) {
    this._with(bytes, (p, l) => this.x.sm_store_put(p, l));
    return hex(this._ret());
  }

  /** A blob by hex digest, or null. */
  getBlob(digest) {
    return this._with(unhex(digest), (p) => (this.x.sm_store_get(p) < 0 ? null : this._ret()));
  }

  /** Hex digests of every blob in the store (to find what a commit added). */
  storeDigests() {
    const n = this.x.sm_store_list();
    const all = this._ret();
    return Array.from({ length: n }, (_, i) => hex(all.subarray(i * 32, i * 32 + 32)));
  }

  /** Mount base + layers (hex digests, bottom to top) as the guest's 9p root. Call before bootLinux.
   *  `params`: { NAME: string | Uint8Array } for the layers' templates, whose chunks must be in the store by now.
   *  `draft`: a layer to put on top as if the guest had made those changes; the next commit covers it too.
   *  `spaceMib`: how much the guest can write (0: the default, 256). */
  attachFs(base, layers = [], params = {}, draft = null, spaceMib = 0) {
    this.x.sm_fs_space(spaceMib);
    for (const [name, value] of Object.entries(params)) {
      this._with(enc.encode(name), (np, nl) =>
        this._with(typeof value === 'string' ? enc.encode(value) : value, (vp, vl) => this._check(this.x.sm_fs_param(np, nl, vp, vl))));
    }
    this._with(unhex(base), (bp) =>
      this._with(unhex(layers.join('')), (lp) =>
        this._with(unhex(draft ?? ''), (dp) => this._check(draft ? this.x.sm_attach_fs_draft(bp, lp, layers.length, dp) : this.x.sm_attach_fs(bp, lp, layers.length)))));
  }

  /** Validate base + layers from the manifests already put in the store: every layer must be intact and
   *  so must everything below it. Works before any machine exists. Returns
   *  `{ ok, error, layers: [{ index, digest, status, entries, bytes, chunkRefs, builtOn, detail, usable }], chunks }`
   *  where `chunks` are the blobs the stack needs and `usable` is false for a layer that is bad or sits on a bad one. */
  checkStack(base, layers = []) {
    this._with(unhex(base), (bp) =>
      this._with(unhex(layers.join('')), (lp) => this.x.sm_check_stack(bp, lp, layers.length)));
    const all = [base, ...layers];
    const rep = { ok: true, error: null, layers: [], chunks: [] };
    for (const line of dec.decode(this._ret()).split('\n')) {
      const f = line.split('\t');
      if (f[0] === 'E') rep.error = f[1];
      else if (f[0] === 'C') rep.chunks.push(f[1]);
      else if (f[0] === 'L') {
        const status = f[2];
        rep.layers.push({ index: +f[1], digest: all[+f[1]], status, entries: +f[3], bytes: +f[4], chunkRefs: +f[5], builtOn: f[6] === '-' ? null : f[6] === '1', detail: f[7] ?? '', usable: status === 'ok' });
      }
    }
    rep.ok = !rep.error && rep.layers.every((l) => l.usable);
    return rep;
  }

  /** Changes a commit would capture right now, without committing: [{ kind: 'A'|'M'|'D', size, path }]. */
  fsChanges() {
    this._check(this.x.sm_fs_changes());
    return dec.decode(this._ret()).split('\n').filter(Boolean).map((l) => {
      const [kind, size, ...p] = l.split('\t');
      return { kind, size: +size, path: p.join('\t') };
    });
  }

  /** Make missing chunks block the guest and show up in fsWanted() (instead of failing). Call after attachFs. */
  setLazy(on = true) { this.x.sm_store_lazy(on ? 1 : 0); }

  /** After run() returned 'fetch': hex digests of the chunks the guest is blocked on. */
  fsWanted() {
    const n = this.x.sm_fs_wanted();
    const all = this._ret();
    return Array.from({ length: n }, (_, i) => hex(all.subarray(i * 32, i * 32 + 32)));
  }

  /** The chunk could not be fetched: reads that need it fail with EIO. */
  fsFail(digest) { this._with(unhex(digest), (p) => this.x.sm_fs_fail(p)); }

  /** Retry the blocked guest request (after putBlob'ing the wanted chunks, or fsFail). */
  fsResume() { this.x.sm_fs_resume(); }

  /** Commit the guest's filesystem changes as a new layer: its hex digest, or null if nothing changed. */
  commit() {
    return this._check(this.x.sm_commit()) === 1 ? hex(this._ret()) : null;
  }

  get exitCode() { return this.x.sm_exit_code(); }
  /** pc, x0..x31 and instret as BigInts (for differential tests). */
  state() {
    const r = [this.x.sm_pc()];
    for (let i = 0; i < 32; i++) r.push(this.x.sm_reg(i));
    r.push(BigInt(this.x.sm_instret()));
    return r;
  }

  get instret() { return Number(this.x.sm_instret()); }

  /** Guest time in milliseconds. */
  get nowMs() { return Number(this.x.sm_now()) / TICKS_PER_MS; }
}
