// Commands, terminals and files in a running machine. Speaks to the agent in the guest (crates/agent/src/proto.rs has the
// records) over streams, each with its own flow control (crates/machine/src/virtio_vsock.rs has the frames).
// Whatever comes from the guest is untrusted: it can make a call fail, or return nonsense, but nothing more.

import { encodeFrame, decodeFrames, OPEN, DATA, CLOSE, ERROR, RESET, WINDOW } from './relay-client.js';

const VERSION = 1;
const START = 1, READ = 2, LIST = 3, REMOVE = 4, MKDIR = 5, WRITE = 6;
const STDIN = 16, END = 17, RESIZE = 18, SIGNAL = 19;
const HELLO = 32, STDOUT = 33, STDERR = 34, TAKEN = 35, EXIT = 36, FAIL = 37, DONE = 38, ENTRY = 39;

const STREAM_WINDOW = 256 * 1024; // frames: what may be on the way to the guest
const INPUT_WINDOW = 256 * 1024;  // input the command has not taken yet
const MAX_RECORD = 1 << 20;
const CHUNK = 32 * 1024;
const GRANT_AT = 64 * 1024;       // tell the guest of read data in steps of this
const UNREAD = 16 << 20;          // output nobody reads is kept up to this; then the command has to wait
const MAX_OUTPUT = 16 << 20;
const AGENT_WAIT_MS = 5000;       // an initramfs with an agent has it running before its shell
const SIGNALS = { HUP: 1, INT: 2, QUIT: 3, ILL: 4, TRAP: 5, ABRT: 6, BUS: 7, FPE: 8, KILL: 9, USR1: 10, SEGV: 11, USR2: 12, PIPE: 13, ALRM: 14, TERM: 15, CONT: 18, STOP: 19, TSTP: 20 };

const enc = new TextEncoder();
const dec = new TextDecoder();
const bytesOf = (data) => (typeof data === 'string' ? enc.encode(data) : data instanceof ArrayBuffer ? new Uint8Array(data) : new Uint8Array(data.buffer, data.byteOffset, data.byteLength));
const u32 = (n) => { const b = new Uint8Array(4); new DataView(b.buffer).setUint32(0, n); return b; };
const view = (b) => new DataView(b.buffer, b.byteOffset, b.byteLength);
const failure = (message, more) => Object.assign(new Error(message), more);

function join(parts) {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let at = 0;
  for (const p of parts) { out.set(p, at); at += p.length; }
  return out;
}

/** One conversation with the agent. `on.record(kind, payload)` gets what it says, `on.end(error)` hears once that it is over. */
class Stream {
  opened = false;
  #guest; #id; #on;
  #out = [];           // bytes that wait for the window
  #window = STREAM_WINDOW;
  #in = new Uint8Array(0);
  #greeted = false;
  #received = 0; #granted = 0;
  #input = [];         // { bytes, done } that waits for the command to take what it has
  #onTheWay = 0;
  #over = false;
  timer = null;
  /** Bytes the user of this stream has not read yet: the guest is told of the others only. */
  held = () => 0;

  constructor(guest, id, on) { this.#guest = guest; this.#id = id; this.#on = on; }

  frame(kind, payload) {
    if (this.#over) return;
    if (kind === OPEN) { this.opened = true; clearTimeout(this.timer); }
    else if (kind === WINDOW && payload.length === 4) { this.#window += view(payload).getUint32(0); this.#flush(); }
    else if (kind === DATA) this.#read(payload);
    else if (kind === CLOSE) this.end(failure('the connection to the guest ended early'));
    else if (kind === ERROR) this.end(failure(dec.decode(payload)));
  }

  #read(bytes) {
    this.#received += bytes.length;
    this.#in = this.#in.length ? join([this.#in, bytes]) : bytes;
    let at = 0;
    while (!this.#over && this.#in.length - at >= 5) {
      const len = view(this.#in).getUint32(at + 1);
      if (len > MAX_RECORD) return this.close(failure('the guest broke the protocol'));
      if (this.#in.length - at < 5 + len) break;
      const kind = this.#in[at];
      this.#record(kind, this.#in.slice(at + 5, at + 5 + len));
      at += 5 + len;
    }
    this.#in = this.#in.slice(at);
    this.grant();
  }

  #record(kind, payload) {
    if (!this.#greeted) {
      if (kind !== HELLO || payload[0] !== VERSION) this.close(failure('the kernel and its initramfs do not go with this version of the SDK: build them again (make linux layer)'));
      this.#greeted = true;
    } else if (kind === TAKEN && payload.length === 4) {
      this.#onTheWay = Math.max(0, this.#onTheWay - view(payload).getUint32(0));
      this.#feed();
    } else if (kind === FAIL) {
      const text = dec.decode(payload), at = text.indexOf('\0');
      this.close(failure(`${text.slice(0, at)}: ${text.slice(at + 1)}`, { code: text.slice(0, at) }));
    } else {
      this.#on.record(kind, payload);
    }
  }

  /** Let the guest send as much as was read. */
  grant() {
    const n = this.#received - this.held() - this.#granted;
    if (this.#over || n < GRANT_AT) return;
    this.#granted += n;
    this.#guest.send(encodeFrame(WINDOW, this.#id, u32(n)));
  }

  record(kind, payload = new Uint8Array(0)) {
    if (this.#over) return;
    this.#out.push(join([[kind], u32(payload.length), payload]));
    this.#flush();
  }

  #flush() {
    while (this.#out.length && this.#window > 0) {
      const next = this.#out[0];
      const n = Math.min(next.length, this.#window, CHUNK);
      this.#window -= n;
      if (n === next.length) this.#out.shift(); else this.#out[0] = next.subarray(n);
      this.#guest.send(encodeFrame(DATA, this.#id, next.subarray(0, n)));
    }
  }

  /** Input. Resolves when it is on its way, which is a good time to send more. */
  input(data) {
    const bytes = bytesOf(data).slice(); // the caller may use its buffer again
    if (this.#over || !bytes.length) return Promise.resolve();
    return new Promise((done) => { this.#input.push({ bytes, done }); this.#feed(); });
  }

  endInput() { this.#input.push({ bytes: null }); this.#feed(); }

  #feed() {
    while (this.#input.length) {
      const next = this.#input[0];
      if (!next.bytes) { this.#input.shift(); this.record(END); continue; }
      const n = Math.min(next.bytes.length, CHUNK, INPUT_WINDOW - this.#onTheWay);
      if (n <= 0) return;
      this.#onTheWay += n;
      this.record(STDIN, next.bytes.subarray(0, n));
      next.bytes = next.bytes.subarray(n);
      if (!next.bytes.length) { this.#input.shift(); next.done(); }
    }
  }

  /** Leave. A command that still runs is ended by it. */
  close(error = null) {
    if (this.#over) return;
    this.#guest.send(encodeFrame(RESET, this.#id, new Uint8Array(0)));
    this.end(error);
  }

  end(error) {
    if (this.#over) return;
    this.#over = true;
    clearTimeout(this.timer);
    this.#guest.forget(this.#id);
    for (const i of this.#input.splice(0)) i.done?.();
    this.#out = [];
    this.#on.end(error);
  }
}

/** Output, as an async iterable of Uint8Array. */
class Output {
  #parts = []; #wake = null; #ended = false; #reading = false; #ignored = false; #stream; #size = 0;
  constructor(stream) { this.#stream = stream; }
  get held() { return Math.max(0, this.#size - (this.#reading ? 0 : UNREAD)); }
  push(bytes) {
    if (this.#ignored) return;
    this.#parts.push(bytes);
    this.#size += bytes.length;
    this.#wake?.();
  }
  end() { this.#ended = true; this.#wake?.(); }
  async* [Symbol.asyncIterator]() {
    this.#reading = true;
    try {
      for (;;) {
        while (this.#parts.length) {
          const p = this.#parts.shift();
          this.#size -= p.length;
          this.#stream().grant();
          yield p;
        }
        if (this.#ended) return;
        await new Promise((r) => { this.#wake = r; });
        this.#wake = null;
      }
    } finally {
      // Nobody will read the rest: do not let the command wait for it.
      this.#ignored = true;
      this.#parts = [];
      this.#size = 0;
      this.#stream().grant();
    }
  }
}

/** The end of a command, from its last record. */
const exitOf = (payload) => {
  const n = payload[4];
  return { exitCode: view(payload).getInt32(0), signal: n ? Object.keys(SIGNALS).find((k) => SIGNALS[k] === n) ?? String(n) : null };
};

/** A running command, from Machine.spawn(). */
class Process {
  #stream;
  constructor(guest, start) {
    /** What it prints, as async iterables of Uint8Array. Read them, or leave the loop: one that is read too slowly makes the command wait. */
    this.stdout = new Output(() => this.#stream);
    this.stderr = new Output(() => this.#stream);
    /** { exitCode, signal }; rejects if it could not be started or the machine ended. What it leaves running does not count. */
    this.exited = new Promise((resolve, reject) => {
      this.#stream = guest.open({
        record: (kind, payload) => {
          if (kind === STDOUT) this.stdout.push(payload);
          else if (kind === STDERR) this.stderr.push(payload);
          else if (kind === EXIT && payload.length === 5) { resolve(exitOf(payload)); this.#stream.close(); }
        },
        end: (error) => { this.stdout.end(); this.stderr.end(); reject(error ?? failure('it was ended')); },
      });
    });
    this.exited.catch(() => {}); // only a problem for who waits for it
    this.#stream.held = () => this.stdout.held + this.stderr.held;
    this.#stream.record(START, start);
  }
  /** Give it input. Resolves when there is room for more. */
  write(data) { return this.#stream.input(data); }
  endInput() { this.#stream.endInput(); }
  /** Send a signal to it and what it started: 'TERM', 'INT', 'KILL'… */
  kill(signal = 'TERM') {
    const n = SIGNALS[String(signal).replace(/^SIG/, '')];
    if (!n) throw new Error(`there is no signal ${signal}`);
    this.#stream.record(SIGNAL, new Uint8Array([n]));
  }
  /** End it and everything it started, and hear no more of it. */
  close() { this.#stream.close(); }
}

/** A terminal, from Machine.terminal(). */
class Terminal {
  #stream; #listeners = new Set(); #early = [];
  constructor(guest, start) {
    /** { exitCode, signal } when its program ended. Rejects if it could not be started, was closed, or the machine ended. */
    this.exited = new Promise((resolve, reject) => {
      this.#stream = guest.open({
        record: (kind, payload) => {
          if (kind === STDOUT) {
            if (!this.#listeners.size) this.#early.push(payload);
            for (const f of [...this.#listeners]) f(payload);
          } else if (kind === EXIT && payload.length === 5) { resolve(exitOf(payload)); this.#stream.close(); }
        },
        end: (error) => { guest.terminals.delete(this); reject(error ?? failure('the terminal was closed')); },
      });
    });
    this.exited.catch(() => {});
    this.#stream.held = () => this.#early.reduce((n, p) => n + p.length, 0);
    this.#stream.record(START, start);
  }
  /** `on('data', listener)`: Uint8Arrays to show. The first listener also gets what came before it. Returns a function that ends it. */
  on(type, listener) {
    if (type !== 'data') throw new Error(`a terminal has no “${type}”`);
    this.#listeners.add(listener);
    for (const p of this.#early.splice(0)) listener(p);
    this.#stream.grant();
    return () => this.#listeners.delete(listener);
  }
  /** Type: a string or bytes. */
  write(data) { return this.#stream.input(data); }
  resize({ cols, rows }) {
    const b = new Uint8Array(4);
    view(b).setUint16(0, cols);
    view(b).setUint16(2, rows);
    this.#stream.record(RESIZE, b);
  }
  /** Close it. Its programs are told (SIGHUP), and ended if that does not end them. */
  close() { this.#stream.close(); }
}

function startRequest(args, { cwd, env = {}, user, cols, rows }) {
  const items = [...args.map((a) => `a${a}`), ...Object.entries(env).map(([k, v]) => `e${k}=${v}`)];
  if (cwd !== undefined) items.push(`d${cwd}`);
  if (user !== undefined) items.push(`u${user}`);
  if (cols !== undefined) items.push(`t${cols}x${rows}`);
  if (items.some((i) => i.includes('\0'))) throw new Error('commands and their environment cannot contain zero bytes');
  const bytes = enc.encode(items.map((i) => `${i}\0`).join(''));
  if (bytes.length > MAX_RECORD) throw new Error('the command is too long: write it to a file and run that');
  return bytes;
}

/** The agent of one machine. `send(frames)` hands frames to it; receive() takes its. */
export class Guest {
  terminals = new Set();
  #streams = new Map();
  #next = 1;
  #met = false;    // it has answered once
  #shell = false;  // the guest is so far that it should
  #ended = null;

  constructor(send) { this.send = send; }

  receive(frames) {
    for (const f of decodeFrames(frames)) {
      this.#met = true;
      this.#streams.get(f.stream)?.frame(f.kind, f.payload);
    }
  }

  open(on) {
    const id = this.#next++;
    const s = new Stream(this, id, on);
    if (this.#ended) { queueMicrotask(() => s.end(failure(this.#ended))); return s; }
    this.#streams.set(id, s);
    this.send(encodeFrame(OPEN, id, new Uint8Array(0)));
    if (this.#shell && !this.#met) this.#expect(s);
    return s;
  }

  forget(id) { this.#streams.delete(id); }

  /** The guest's shell is up. An agent would be, too. */
  shellSeen() {
    if (this.#shell) return;
    this.#shell = true;
    if (!this.#met) for (const s of this.#streams.values()) this.#expect(s);
  }

  #expect(s) {
    s.timer = setTimeout(() => { if (!s.opened) s.close(failure('the initramfs has no agent to run commands for the host: build it again (make linux layer)')); }, AGENT_WAIT_MS);
  }

  /** The machine is gone. */
  end(why) {
    this.#ended ??= why;
    for (const s of [...this.#streams.values()]) s.end(failure(why));
  }

  spawn(args, options = {}) {
    if (!Array.isArray(args) || !args.length) throw new TypeError('spawn takes a program and its arguments, as an array');
    return new Process(this, startRequest(args, { cwd: options.cwd, env: options.env, user: options.user }));
  }

  exec(command, { cwd, env, user, input, signal, timeoutMs, maxOutput = MAX_OUTPUT } = {}) {
    return new Promise((resolve, reject) => {
      signal?.throwIfAborted();
      const start = startRequest(typeof command === 'string' ? ['/bin/sh', '-c', command] : command, { cwd, env, user });
      const out = { [STDOUT]: [], [STDERR]: [] };
      let size = 0, timer = null;
      const text = () => ({ stdout: dec.decode(join(out[STDOUT])), stderr: dec.decode(join(out[STDERR])) });
      const cancel = () => s.close(signal.reason);
      const s = this.open({
        record: (kind, payload) => {
          if (out[kind]) {
            const room = maxOutput - size;
            out[kind].push(payload.length > room ? payload.slice(0, room) : payload);
            size += payload.length;
            if (size > maxOutput) s.close(failure(`the command printed more than ${maxOutput} bytes and was ended`, { code: 'EMAXOUTPUT', ...text() }));
          } else if (kind === EXIT && payload.length === 5) {
            resolve({ ...text(), ...exitOf(payload) });
            s.close();
          }
        },
        end: (error) => { clearTimeout(timer); signal?.removeEventListener('abort', cancel); reject(error); },
      });
      signal?.addEventListener('abort', cancel);
      if (timeoutMs) timer = setTimeout(() => s.close(failure(`the command took longer than ${timeoutMs} ms and was ended`, { code: 'ETIMEDOUT', ...text() })), timeoutMs);
      s.record(START, start);
      if (input !== undefined) s.input(input);
      s.endInput();
    });
  }

  terminal({ cols = 80, rows = 24, command, cwd, env, user } = {}) {
    const args = command === undefined ? [] : typeof command === 'string' ? ['/bin/sh', '-c', command] : command;
    const t = new Terminal(this, startRequest(args, { cwd, env, user, cols, rows }));
    this.terminals.add(t);
    return t;
  }

  /** A file operation: resolves with the records it answered. */
  #ask(kind, path, before, then) {
    return new Promise((resolve, reject) => {
      if (typeof path !== 'string' || !path.startsWith('/')) throw new Error('paths in the guest are absolute: they start with “/”');
      const got = [];
      const s = this.open({
        record: (k, payload) => { if (k === DONE) { resolve(got); s.close(); } else if (k === STDOUT || k === ENTRY) got.push(payload); },
        end: (error) => reject(error && Object.assign(error, { message: `${path}: ${error.message}` })),
      });
      s.record(kind, join([before ?? [], enc.encode(path)]));
      then?.(s);
    });
  }

  async readFile(path, encoding) {
    const bytes = join(await this.#ask(READ, path));
    return encoding ? new TextDecoder(encoding).decode(bytes) : bytes;
  }

  async writeFile(path, data, { mode = 0 } = {}) {
    await this.#ask(WRITE, path, u32(mode), (s) => { s.input(data); s.endInput(); });
  }

  async list(path) {
    return (await this.#ask(LIST, path)).map((b) => {
      const v = view(b), [name, target] = dec.decode(b.subarray(21)).split('\0');
      const type = { f: 'file', d: 'directory', l: 'link' }[String.fromCharCode(b[0])] ?? 'other';
      return { name, type, mode: v.getUint32(1) & 0o7777, size: Number(v.getBigUint64(5)), modified: new Date(Number(v.getBigInt64(13)) * 1000), ...(type === 'link' && { target }) };
    }).sort((a, b) => (a.name < b.name ? -1 : 1));
  }

  async remove(path) { await this.#ask(REMOVE, path); }
  async mkdir(path) { await this.#ask(MKDIR, path); }
}
