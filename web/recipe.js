// Commands that make a layer: a machine of its own is booted, the commands are typed into its shell, and what
// they changed is committed. The same protocol as `subimago build` (crates/cli/src/build.rs).

const DONE = '@@subimago '; // printed by the guest after each step, followed by the exit status
const MAX_LINE = 4000;      // the tty's line buffer: longer input lines are silently cut
const enc = new TextEncoder();

/** One command per line, with or without `RUN`; `\` continues a line, `#` starts a comment. */
export function parseCommands(text) {
  const out = [];
  let pending = '';
  for (const raw of text.split('\n')) {
    const line = raw.trim();
    if (line.startsWith('#') || (!line && !pending)) continue;
    if (line.endsWith('\\')) { pending += line.slice(0, -1); continue; }
    const whole = pending + line;
    pending = '';
    const op = /^(FROM|COPY|ADD|TEMPLATE|ENV|WORKDIR|USER|ARG|CMD|ENTRYPOINT)\s/.exec(whole)?.[1];
    if (op === 'FROM') throw new Error('FROM: choose what to build on with “Build on” instead');
    if (op === 'COPY' || op === 'ADD') throw new Error(`${op}: add the files above instead`);
    if (op === 'TEMPLATE') throw new Error('TEMPLATE: add the file above instead, with its {{subimago:NAME}} placeholder');
    if (op) throw new Error(`${op} is not supported, only RUN`);
    const cmd = whole.replace(/^RUN(\s+|$)/, '').trim();
    if (!cmd) throw new Error('RUN needs a command');
    if (enc.encode(cmd).length > MAX_LINE) throw new Error('a command is too long: add it as a script file and run that');
    out.push(cmd);
  }
  if (pending) throw new Error('the last command ends in “\\”');
  return out;
}

/** A console line as a person would see it: no colours, and only what a progress bar ended on. */
export const plain = (line) => line.replace(/\x1b8/g, '\r') // apk goes back to a saved position instead of the line's start
  .replace(/\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[7=>]/g, '').split('\r').filter(Boolean).at(-1) ?? '';

/**
 * Boot `start` (the worker's start message) and run `commands` in order; the first that fails ends it.
 * `log(line)` gets what happens. Returns the committed layer, { digest, blobs }; digest is null if nothing changed.
 */
export async function runCommands({ start, transfer = [], commands, log, signal }) {
  const worker = new Worker('worker.js', { type: 'module' });
  const dec = new TextDecoder();
  let text = '', wake = null, failure = null, committed = null;
  const poke = () => { wake?.(); wake = null; };
  const fail = (message) => { failure ??= new Error(message); poke(); };
  worker.onerror = (e) => fail(e.message || 'the worker failed');
  worker.onmessage = ({ data: m }) => {
    if (m.type === 'output') { text += dec.decode(m.data, { stream: true }); poke(); }
    else if (m.type === 'commit') { committed = m; poke(); }
    else if (m.type === 'commit-failed' || m.type === 'error') fail(m.message);
    else if (m.type === 'exit') fail(m.reboot ? 'the machine rebooted' : `the machine powered off (status ${m.code})`);
  };
  const cancel = () => fail('cancelled');
  signal?.addEventListener('abort', cancel);
  if (signal?.aborted) cancel();
  /** Wait until `ready()` returns something, looking again whenever the worker says anything. */
  const until = async (ready) => {
    for (;;) {
      if (failure) throw failure;
      const v = ready();
      if (v !== undefined) return v;
      await new Promise((r) => { wake = r; });
    }
  };
  const command = async (input, echo) => {
    const data = enc.encode(`${input}\necho "${DONE}$?"\n`);
    worker.postMessage({ type: 'input', data }, [data.buffer]);
    return until(() => {
      for (let end; (end = text.indexOf('\n')) >= 0; ) {
        const line = text.slice(0, end);
        text = text.slice(end + 1);
        const at = line.indexOf(DONE);
        const shown = plain(at < 0 ? line : line.slice(0, at));
        if (echo && (at < 0 || shown)) log(shown);
        if (at >= 0) return parseInt(line.slice(at + DONE.length), 10);
      }
      return undefined;
    });
  };
  try {
    log('booting a machine to build in…');
    worker.postMessage(start, transfer);
    await until(() => (text.includes('\x1b[6n') ? true : undefined)); // the shell asks where the cursor is: a prompt
    text = '';
    await command('stty -echo; PS1=; PS2=', false); // so that the console carries only what the commands print
    for (const cmd of commands) {
      log(`RUN ${cmd}`);
      const status = await command(`(set -e\n${cmd}\n) </dev/null`, true);
      if (status !== 0) throw new Error(`“${cmd}” failed with status ${status}`);
    }
    // The guest caches writes: flush before reading its changes.
    if (await command('sync', false) !== 0) throw new Error('sync failed');
    log('saving what changed…');
    worker.postMessage({ type: 'commit', known: [] });
    const { digest, blobs } = await until(() => committed ?? undefined);
    return { digest, blobs };
  } finally {
    signal?.removeEventListener('abort', cancel);
    worker.terminate();
  }
}
