// JS wrapper around subimago.wasm's C ABI. Works in a page, a Worker, or Node.

const STOP = ['budget', 'idle', 'exit', 'reboot', 'sleep'];
/** `time` ticks per millisecond (the guest's timebase is 10 MHz). */
export const TICKS_PER_MS = 10_000;
const enc = new TextEncoder();
const dec = new TextDecoder();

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
    return STOP[this._check(this.x.sm_run(budget))];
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

  get exitCode() { return this.x.sm_exit_code(); }
  get instret() { return Number(this.x.sm_instret()); }
}
