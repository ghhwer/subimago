// Client for the network of a subimago-server, over fetch. Zero dependencies; works in a page,
// a Worker, or Node >= 18. See docs/RELAY.md for the protocol.

export const OPEN = 1, DATA = 2, CLOSE = 3, ERROR = 4, RESET = 5, RESOLVE = 6, WINDOW = 7, PING = 8, UDP = 9;
const HEADER = 9;
const MAX_PAYLOAD = 64 * 1024;
const POLL_MS = 25000;
const GRANT_AT = 64 * 1024; // automatic window grants are batched up to this
const enc = new TextEncoder();
const dec = new TextDecoder();

export function encodeFrame(kind, stream, payload) {
  const out = new Uint8Array(HEADER + payload.length);
  const dv = new DataView(out.buffer);
  out[0] = kind;
  dv.setUint32(1, stream);
  dv.setUint32(5, payload.length);
  out.set(payload, HEADER);
  return out;
}

export function* decodeFrames(buf) {
  const dv = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);
  for (let i = 0; i < buf.length; ) {
    const len = dv.getUint32(i + 5);
    yield { kind: buf[i], stream: dv.getUint32(i + 1), payload: buf.subarray(i + HEADER, i + HEADER + len) };
    i += HEADER + len;
  }
}

function concat(parts) {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let o = 0;
  for (const p of parts) { out.set(p, o); o += p.length; }
  return out;
}

export class RelayStream {
  constructor(client, id) {
    this._c = client;
    this.id = id;
    this._onData = null;  // set via the onData property: (Uint8Array) => void
    this.onClose = null;  // () => void   remote finished; stream is gone
    this.onError = null;  // (Error) => void
    this.done = false;
    /** Grant the server more window as soon as onData returns. Set false to call grant() yourself. */
    this.autoGrant = true;
    this._ungranted = 0;
    this._early = [];     // data that arrived before onData was set
    this.opened = new Promise((res, rej) => { this._open = { res, rej }; });
    this.opened.catch(() => {}); // callers may rely on onError instead
  }
  /** Queue bytes for the remote side. Order is preserved. Resolves once the relay has taken them. */
  write(bytes) {
    if (this.done) throw new Error('stream closed');
    let sent = Promise.resolve();
    for (let o = 0; o < bytes.length; o += MAX_PAYLOAD) {
      sent = this._c._send(DATA, this.id, bytes.subarray(o, o + MAX_PAYLOAD));
    }
    return sent;
  }
  /** Tell the relay it may send `n` more bytes of this stream. */
  grant(n) {
    if (this.done || !n) return;
    const p = new Uint8Array(4);
    new DataView(p.buffer).setUint32(0, n);
    this._c._send(WINDOW, this.id, p);
  }
  _deliver(p) {
    this._onData(p);
    if (!this.autoGrant) return;
    this._ungranted += p.length;
    if (this._ungranted >= GRANT_AT) { this.grant(this._ungranted); this._ungranted = 0; }
  }
  /** Half-close: no more data from us; remote may keep sending. */
  end() { if (!this.done) this._c._send(CLOSE, this.id, new Uint8Array(0)); }
  /** Abort immediately. */
  reset() {
    if (this.done) return;
    this._c._send(RESET, this.id, new Uint8Array(0));
    this._finish(null);
  }
  get onData() { return this._onData; }
  set onData(fn) {
    this._onData = fn;
    const early = this._early; this._early = [];
    if (fn) early.forEach((p) => this._deliver(p)); else this._early = early;
  }
  _data(p) {
    if (this._onData) this._deliver(p); else this._early.push(p);
  }
  _finish(err) {
    if (this.done) return;
    this.done = true;
    this._c._streams.delete(this.id);
    if (err) { this._open.rej(err); this.onError?.(err); } else { this.onClose?.(); }
  }
}

export class RelayClient {
  /**
   * @param {string} baseUrl  e.g. "http://127.0.0.1:8787"
   * @param {{token?: string, fetch?: typeof fetch, onExchange?: (e: {wait: number, ms: number}) => void}} [opts]
   *   onExchange: called after each request that carried or collected frames (for telemetry).
   */
  constructor(baseUrl, opts = {}) {
    this.base = baseUrl.replace(/\/$/, '');
    this.token = opts.token;
    this.onExchange = opts.onExchange;
    this._fetch = opts.fetch ?? globalThis.fetch.bind(globalThis);
    this._streams = new Map();
    this._lookups = new Map();
    this._nextId = 1;
    this._outbox = [];
    this._sending = false;
    this._polling = false;
    this._nextSeq = 0;
    this._pendingSeq = new Map();
    this.sid = null;
    this.dead = null;
  }

  _headers(extra = {}) {
    return this.token ? { ...extra, Authorization: `Bearer ${this.token}` } : extra;
  }

  async connect() {
    const r = await this._fetch(`${this.base}/v1/session`, { method: 'POST', headers: this._headers() });
    if (!r.ok) throw new Error(`relay refused session: ${r.status} ${await r.text()}`);
    this.sid = (await r.json()).id;
    return this;
  }

  /** Open a TCP stream to host:port. Returns immediately; await `.opened`. */
  open(host, port) {
    return this._open(OPEN, host, port);
  }

  /** Open a UDP flow to an address: each write is one datagram, each onData call one received. */
  openUdp(ip, port) {
    const s = this._open(UDP, ip, port);
    s.autoGrant = false; // datagrams have no window
    return s;
  }

  _open(kind, host, port) {
    if (this.dead) throw this.dead;
    const id = this._nextId++;
    const s = new RelayStream(this, id);
    this._streams.set(id, s);
    this._send(kind, id, enc.encode(host.includes(':') ? `[${host}]:${port}` : `${host}:${port}`));
    this._ensurePolling();
    return s;
  }

  /** The addresses of a host name, as strings, resolved by the relay. */
  async resolve(name) {
    return (await this._ask(RESOLVE, name)).split('\n').filter(Boolean);
  }

  /** Resolves if the relay heard back from the address; rejects if not, or if it does not ping. */
  async ping(ip) {
    await this._ask(PING, ip);
  }

  // A request with one answer.
  _ask(kind, text) {
    if (this.dead) return Promise.reject(this.dead);
    const id = this._nextId++;
    return new Promise((res, rej) => {
      this._lookups.set(id, { res, rej });
      this._send(kind, id, enc.encode(text));
      this._ensurePolling();
    });
  }

  /** True while nothing is open or being looked up. */
  get idle() { return !this._streams.size && !this._lookups.size; }

  /** End the session; the relay drops all of its streams. */
  async close() {
    this._fail(new Error('client closed'));
    if (this.sid) await this._fetch(`${this.base}/v1/session/${this.sid}`, { method: 'DELETE', headers: this._headers() }).catch(() => {});
  }

  _send(kind, stream, payload) {
    return new Promise((res, rej) => {
      this._outbox.push({ frame: encodeFrame(kind, stream, payload), res, rej });
      this._pump();
    }).catch(() => {}); // failures reach the streams through _fail
  }

  // One request at a time carries our frames, so they reach the relay in order.
  async _pump() {
    if (this._sending) return;
    this._sending = true;
    try {
      while (this._outbox.length && !this.dead) {
        const batch = this._outbox.splice(0);
        await this._exchange(concat(batch.map((b) => b.frame)), 0);
        batch.forEach((b) => b.res());
      }
    } catch (e) { this._fail(e); }
    this._sending = false;
  }

  // One long-poll in flight while any stream is alive.
  async _ensurePolling() {
    if (this._polling) return;
    this._polling = true;
    try {
      while (!this.idle && !this.dead) await this._exchange(new Uint8Array(0), POLL_MS);
    } catch (e) { this._fail(e); }
    this._polling = false;
  }

  async _exchange(body, wait) {
    const began = performance.now();
    const r = await this._fetch(`${this.base}/v1/session/${this.sid}/exchange?wait=${wait}`, {
      method: 'POST', headers: this._headers({ 'Content-Type': 'application/octet-stream' }), body,
    });
    if (!r.ok) throw new Error(`relay error ${r.status}: ${await r.text()}`);
    const seq = Number(r.headers.get('x-seq'));
    this._pendingSeq.set(seq, new Uint8Array(await r.arrayBuffer()));
    this.onExchange?.({ wait, ms: performance.now() - began });
    // Concurrent exchanges can finish out of order; the relay's sequence numbers restore it.
    while (this._pendingSeq.has(this._nextSeq)) {
      const buf = this._pendingSeq.get(this._nextSeq);
      this._pendingSeq.delete(this._nextSeq++);
      for (const f of decodeFrames(buf)) this._dispatch(f);
    }
  }

  _dispatch(f) {
    const lookup = this._lookups.get(f.stream);
    if (lookup) {
      this._lookups.delete(f.stream);
      const text = dec.decode(f.payload);
      return f.kind === ERROR ? lookup.rej(new Error(text)) : lookup.res(text);
    }
    const s = this._streams.get(f.stream);
    if (!s) return;
    if (f.kind === OPEN) s._open.res();
    else if (f.kind === DATA) s._data(f.payload);
    else if (f.kind === CLOSE) s._finish(null);
    else if (f.kind === ERROR) s._finish(new Error(dec.decode(f.payload)));
  }

  _fail(err) {
    if (this.dead) return;
    this.dead = err;
    for (const s of [...this._streams.values()]) s._finish(err);
    for (const l of this._lookups.values()) l.rej(err);
    this._lookups.clear();
    this._outbox.splice(0).forEach((b) => b.rej(err));
  }
}

/** Convenience: collect everything a stream sends until it closes. */
export function readAll(stream) {
  return new Promise((resolve, reject) => {
    const parts = [];
    stream.onError = reject;
    stream.onClose = () => resolve(concat(parts));
    stream.onData = (p) => parts.push(p.slice());
  });
}
