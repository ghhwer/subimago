// Takes the guest's place behind a stubbed Worker `w`: `reply(args)` says what a command prints and its status, or
// returns nothing to leave it running. `agent.seen` has the arguments of all commands.
import { decodeFrames, encodeFrame, OPEN, DATA } from '../sdk/relay-client.js';

const START = 1, HELLO = 32, STDOUT = 33, EXIT = 36;
const record = (kind, payload) => Buffer.concat([Buffer.from([kind, 0, 0, payload.length >> 8, payload.length & 255]), Buffer.from(payload)]);

export function fakeAgent(w, reply) {
  const agent = { seen: [], streams: new Map() };
  const say = (kind, stream, payload) => w.onmessage({ data: { type: 'guest', data: encodeFrame(kind, stream, new Uint8Array(payload)) } });
  agent.print = (stream, text) => say(DATA, stream, record(STDOUT, text));
  agent.exit = (stream, code) => say(DATA, stream, record(EXIT, [0, 0, 0, code, 0]));
  const hear = (m) => {
    if (m.type !== 'guest') return;
    for (const f of decodeFrames(m.data)) {
      if (f.kind === OPEN) { say(OPEN, f.stream, []); say(DATA, f.stream, record(HELLO, [1])); }
      if (f.kind !== DATA || f.payload[0] !== START) continue;
      const items = Buffer.from(f.payload.subarray(5)).toString().split('\0').filter(Boolean);
      const args = items.filter((i) => i[0] === 'a').map((i) => i.slice(1));
      agent.seen.push(args);
      agent.streams.set(f.stream, items);
      const r = reply(args, f.stream);
      if (!r) continue;
      if (r.print) agent.print(f.stream, r.print);
      agent.exit(f.stream, r.status ?? 0);
    }
  };
  const later = (m) => setTimeout(() => hear(m), 0); // as a real one: never before postMessage returns
  w.sent.forEach(later);
  const post = w.postMessage.bind(w);
  w.postMessage = (m) => { post(m); later(m); };
  return agent;
}
