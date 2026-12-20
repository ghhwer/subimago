// JS wrapper around subimago.wasm's C ABI. Works in a page, a Worker, or Node.

const STOP = ['budget', 'idle', 'exit', 'reboot', 'sleep', 'fetch'];
/** `time` ticks per millisecond (the guest's timebase is 10 MHz). */
export const TICKS_PER_MS = 10_000;
const enc = new TextEncoder();
const dec = new TextDecoder();
const hex = (b) => Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');
const unhex = (s) => Uint8Array.from(s.match(/../g) ?? [], (h) => parseInt(h, 16));

export class Subimago {
  /** @param {BufferSource | Response | string} source wasm bytes, a fetch Response, or a URL */
  static async load(source) {
    let bytes = source;
    if (typeof source === 'string') bytes = await fetch(source);
    if (typeof Response !== 'undefined' && bytes instanceof Response) bytes = await bytes.arrayBuffer();
    const { instance } = await WebAssembly.instantiate(bytes, {});
    return new Subimago(instance.exports);
  }

  constructor(x) {
    this.x = x;
    this.jit = null;
  }

  /**
   * Turn on the block JIT: hot blocks are compiled to wasm by the emulator and installed here
   * between run() slices. Returns false when the host cannot (no exported function table).
   */
  enableJit() {
    const t = this.x.__indirect_function_table;
    if (!t || !this.x.sm_jit_slots) return false;
    const base = t.grow(this.x.sm_jit_slots());
    this._check(this.x.sm_jit_enable(base));
    this.jit = { table: t, base, installed: 0, bytes: 0 };
    this._env = { env: { memory: this.x.memory, ld: this.x.sm_jit_ld, st: this.x.sm_jit_st } };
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
      this.jit.table.set(this.jit.base + idx, inst.exports.f);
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
    return dec.decode(this.mem.subarray(this.x.sm_error_ptr(), this.x.sm_error_ptr() + n));
  }

  _check(rc) {
    if (rc < 0) throw new Error(this._error() || 'subimago error');
    return rc;
  }

  /**
   * @param {{ramMib?: number, sbi?: boolean, fastForward?: boolean}} [o]
   *   sbi: S-mode guest (Linux). fastForward: skip idle time instantly (tests); false: run() returns
   *   'sleep' and the host waits sleepTicks / TICKS_PER_MS milliseconds, then calls skipTime().
   */
  create({ ramMib = 256, sbi = true, fastForward = true } = {}) {
    this._check(this.x.sm_create(ramMib, sbi ? 1 : 0, fastForward ? 1 : 0));
    return this;
  }

  /** Boot a Linux Image (+ optional initramfs). Throws with the machine's message on failure. */
  bootLinux(kernel, initrd, cmdline) {
    this._with(kernel, (kp, kl) =>
      this._with(initrd ?? new Uint8Array(0), (ip, il) =>
        this._with(enc.encode(cmdline), (cp, cl) => this._check(this.x.sm_boot_linux(kp, kl, ip, il, cp, cl)))));
  }

  /** Load a flat binary at 0x80000000. `supervisor`: enter S-mode (machine must be created with sbi). */
  loadFlat(bytes, { supervisor = false } = {}) {
    this._with(bytes, (p, l) => this._check(this.x.sm_load_flat(p, l, supervisor ? 1 : 0)));
  }

  /** Run up to `budget` instructions: 'budget' | 'idle' | 'exit' | 'reboot'. */
  run(budget) {
    const r = STOP[this._check(this.x.sm_run(budget))];
    if (this.jit) this._jitInstall();
    return r;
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

  /** Tell the guest `ticks` of time passed while the host waited. */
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

  /** Mount base + layers (hex digests, bottom to top) as the guest's 9p root. Call before bootLinux. */
  attachFs(base, layers = []) {
    this._with(unhex(base), (bp) =>
      this._with(unhex(layers.join('')), (lp) => this._check(this.x.sm_attach_fs(bp, lp, layers.length))));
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
    r.push(this.x.sm_instret());
    return r;
  }

  get instret() { return Number(this.x.sm_instret()); }
}
