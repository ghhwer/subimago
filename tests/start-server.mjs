// Starts the real subimago-server for a test: { url (without a slash at the end), stop, said() }, or null if it is not built.
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { existsSync } from 'node:fs';

const BIN = new URL('../target/debug/subimago-server', import.meta.url).pathname;

export async function startServer(...args) {
  if (!existsSync(BIN)) return null;
  const { SUBIMAGO_KERNELS, SUBIMAGO_STORE, SUBIMAGO_SERVER_TOKEN, ...env } = process.env; // yours are not the tests'
  const p = spawn(BIN, ['--listen', '127.0.0.1:0', ...args], { env, stdio: ['ignore', 'pipe', 'pipe'] });
  let out = '', err = '';
  p.stderr.on('data', (d) => { err += d; });
  const url = await new Promise((resolve, reject) => {
    p.stdout.on('data', (d) => { out += d; const m = /(http:\/\/\S+)\/ /.exec(out); if (m) resolve(m[1]); });
    p.on('exit', (code) => reject(new Error(`subimago-server ended with ${code}: ${err}`)));
  });
  await new Promise((r) => setTimeout(r, 50)); // for what it said on the other pipe
  return { url, said: () => err, stop: async () => { if (p.exitCode === null) { const ended = once(p, 'exit'); p.kill(); await ended; } } };
}
