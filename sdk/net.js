// The guest's way out: carries the gateway's requests (crates/net) over a subimago relay.
// Both speak relay-protocol frames (docs/RELAY.md); this maps them onto RelayClient, which
// owns the HTTP side. Works in a Worker or Node.
import { RelayClient, encodeFrame, decodeFrames, OPEN, DATA, CLOSE, ERROR, RESET, RESOLVE, WINDOW, PING, UDP } from './relay-client.js';

// A session with nothing open is not polled, so the relay eventually drops it (120 s by default).
const STALE_MS = 60_000;
const RECENT = 8;
const enc = new TextEncoder();
const dec = new TextDecoder();
const u32 = (n) => { const b = new Uint8Array(4); new DataView(b.buffer).setUint32(0, n); return b; };

export class NetBridge {
  /** @param {{relayUrl: string, token?: string, deliver: (frames: Uint8Array) => void}} o */
  constructor({ relayUrl, token, deliver }) {
    this.url = relayUrl;
    this.token = token;
    this.deliver = deliver;
    this.streams = new Map(); // gateway stream id -> RelayStream
    this.client = null;
    this.used = 0;
    this.queue = Promise.resolve(); // requests are carried out in the order the gateway made them
    this.closed = false;
    // For the performance sidebar: totals, and what happened last (newest first).
    this.totals = { connections: 0, udp: 0, failed: 0, lookups: 0, pings: 0, unanswered: 0, sent: 0, received: 0, requests: 0 };
    this.latency = 0; // smoothed round trip of requests that did not wait for data, ms
    this.recent = [];
    this.names = new Map(); // address -> the name the guest looked up to get it
  }

  /** A snapshot of what has gone through. */
  stats() {
    const open = [...this.streams.values()].filter((s) => !s.datagrams).length;
    return { ...this.totals, open, latency: this.latency, recent: this.recent.map((r) => ({ ...r })) };
  }

  _note(what) {
    const entry = { what, state: '\u2026', sent: 0, received: 0, began: performance.now() };
    this.recent = [entry, ...this.recent].slice(0, RECENT);
    return entry;
  }

  _took(entry, state) {
    entry.state = `${state} \u00b7 ${(performance.now() - entry.began).toFixed(0)} ms`;
  }

  _exchanged({ wait, ms }) {
    this.totals.requests++;
    if (!wait) this.latency = this.latency ? this.latency * 0.8 + ms * 0.2 : ms;
  }

  /** Requests from `Subimago.netTake()`. */
  handle(frames) {
    for (const f of decodeFrames(frames)) this.queue = this.queue.then(() => this._one(f));
  }

  close() {
    this.closed = true;
    this.client?.close();
  }

  _emit(kind, id, payload = new Uint8Array(0)) {
    if (!this.closed) this.deliver(encodeFrame(kind, id, payload));
  }

  _error(id, e) {
    this.streams.delete(id);
    this._emit(ERROR, id, enc.encode(String(e.message ?? e)));
  }

  // A live session, replacing one that failed or may have expired.
  async _session() {
    const c = this.client;
    if (c && !c.dead && !(c.idle && performance.now() - this.used > STALE_MS)) return c;
    c?.close();
    this.client = await new RelayClient(this.url, { token: this.token, onExchange: (e) => this._exchanged(e) }).connect();
    return this.client;
  }

  async _one({ kind, stream: id, payload }) {
    const s = this.streams.get(id);
    try {
      if (kind === OPEN) {
        const target = dec.decode(payload);
        const at = target.lastIndexOf(':');
        const host = target.slice(0, at), port = target.slice(at + 1);
        const log = this._note(`${this.names.get(host) ?? host}:${port}`);
        this.totals.connections++;
        const c = await this._session();
        const t = c.open(host, Number(port));
        t.log = log;
        t.autoGrant = false; // the gateway says when the guest has taken the data
        t.opened.then(() => { this._took(log, 'open'); this._emit(OPEN, id); }, () => {});
        t.onData = (p) => { log.received += p.length; this.totals.received += p.length; this._emit(DATA, id, p); };
        t.onClose = () => { log.state = 'closed'; this.streams.delete(id); this._emit(CLOSE, id); };
        t.onError = (e) => { log.state = String(e.message ?? e); this.totals.failed++; this._error(id, e); };
        this.streams.set(id, t);
      } else if (kind === UDP) {
        const target = dec.decode(payload);
        const at = target.lastIndexOf(':');
        const host = target.slice(0, at), port = target.slice(at + 1);
        const log = this._note(`udp ${this.names.get(host) ?? host}:${port}`);
        log.state = 'open';
        this.totals.udp++;
        const c = await this._session();
        const t = c.openUdp(host, Number(port));
        t.log = log;
        t.datagrams = true;
        t.opened.catch(() => {});
        t.onData = (p) => { log.received += p.length; this.totals.received += p.length; this._emit(DATA, id, p); };
        t.onClose = () => { log.state = 'closed'; this.streams.delete(id); this._emit(CLOSE, id); };
        t.onError = (e) => { log.state = String(e.message ?? e); this.totals.failed++; this._error(id, e); };
        this.streams.set(id, t);
      } else if (kind === RESOLVE) {
        const name = dec.decode(payload);
        const log = this._note(`look up ${name}`);
        this.totals.lookups++;
        const c = await this._session();
        c.resolve(name).then(
          (addrs) => {
            this._took(log, addrs[0] ?? 'no address');
            for (const a of addrs) this.names.set(a, name);
            while (this.names.size > 256) this.names.delete(this.names.keys().next().value);
            this._emit(RESOLVE, id, enc.encode(addrs.join('\n')));
          },
          (e) => { log.state = String(e.message); this._error(id, e); });
      } else if (kind === PING) {
        const ip = dec.decode(payload);
        const log = this._note(`ping ${this.names.get(ip) ?? ip}`);
        this.totals.pings++;
        const c = await this._session();
        c.ping(ip).then(
          () => { this._took(log, 'reply'); this._emit(PING, id); },
          (e) => { log.state = String(e.message); this.totals.unanswered++; this._error(id, e); });
      } else if (s && !s.done) {
        if (kind === DATA) {
          s.log.sent += payload.length;
          this.totals.sent += payload.length;
          const taken = s.write(payload);
          if (!s.datagrams) taken.then(() => this._emit(WINDOW, id, u32(payload.length)));
        }
        else if (kind === CLOSE) s.end();
        else if (kind === WINDOW) s.grant(new DataView(payload.buffer, payload.byteOffset).getUint32(0));
        else if (kind === RESET) { s.log.state = 'reset'; s.onClose = s.onError = null; this.streams.delete(id); s.reset(); }
      }
      this.used = performance.now();
    } catch (e) {
      this._error(id, e);
    }
  }
}
