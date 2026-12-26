// Commands that make a layer: a machine of its own is booted, the commands run in it one after the other, and what
// they changed is committed. The same as `subimago build` does (crates/cli/src/build.rs).

const MAX_COMMAND = 128 * 1024 - 100; // Linux's limit for one argument, less what runCommands adds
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
    const op = /^(FROM|BUILD|COPY|ADD|TEMPLATE|ENV|WORKDIR|USER|ARG|CMD|ENTRYPOINT)\s/.exec(whole)?.[1];
    if (op === 'FROM') throw new Error('FROM: choose what to build on with “Build on” instead');
    if (op === 'BUILD') throw new Error('BUILD: choose memory, cores and disk below instead');
    if (op === 'COPY' || op === 'ADD') throw new Error(`${op}: add the files above instead`);
    if (op === 'TEMPLATE') throw new Error('TEMPLATE: add the file above instead, with its {{subimago:NAME}} placeholder');
    if (op) throw new Error(`${op} is not supported, only RUN`);
    const cmd = whole.replace(/^RUN(\s+|$)/, '').trim();
    if (!cmd) throw new Error('RUN needs a command');
    if (enc.encode(cmd).length > MAX_COMMAND) throw new Error('a command is too long: add it as a script file and run that');
    out.push(cmd);
  }
  if (pending) throw new Error('the last command ends in “\\”');
  return out;
}

/** A console line as a person would see it: no colours, and only what a progress bar ended on. */
export const plain = (line) => line.replace(/\x1b8/g, '\r') // apk goes back to a saved position instead of the line's start
  .replace(/\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[7=>]/g, '').split('\r').filter(Boolean).at(-1) ?? '';

/**
 * Run `commands` in order in a `machine` that was just booted, and stop it; the first that fails ends it.
 * `log(line)` gets what happens. Returns the committed layer, { digest, blobs }; digest is null if nothing changed.
 */
export async function runCommands(machine, commands, { log = () => {}, signal } = {}) {
  let process = null, cancelled = false;
  const cancel = () => { cancelled = true; process?.close(); machine.stop(); };
  signal?.addEventListener('abort', cancel);
  const run = async (command, echo) => {
    process = machine.spawn(['/bin/sh', '-c', command], { cwd: '/' });
    process.endInput();
    const dec = new TextDecoder();
    let text = '';
    for await (const bytes of process.stdout) {
      const lines = (text + dec.decode(bytes, { stream: true })).split('\n');
      text = lines.pop();
      if (echo) lines.forEach((l) => log(plain(l)));
    }
    if (echo && plain(text)) log(plain(text));
    return (await process.exited).exitCode;
  };
  try {
    signal?.throwIfAborted();
    log('booting a machine to build in…');
    await run('true', false);
    for (const cmd of commands) {
      log(`RUN ${cmd}`);
      const status = await run(`set -e; exec 2>&1\n${cmd}\n`, true);
      if (status !== 0) throw new Error(`“${cmd}” failed with status ${status}`);
    }
    // The guest caches writes: flush before reading its changes.
    if (await run('sync', false) !== 0) throw new Error('sync failed');
    log('saving what changed…');
    return await machine.commit();
  } catch (e) {
    throw cancelled || signal?.aborted ? new Error('cancelled') : e;
  } finally {
    signal?.removeEventListener('abort', cancel);
    machine.stop();
  }
}
