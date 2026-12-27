// Starts `subimago serve` for a test, on a port that is free.
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { fileURLToPath } from 'node:url';

const program = new URL('../target/release/subimago', import.meta.url).pathname;

/** `kernels` and `store` are folders. Returns where it listens, and how to stop it, which takes until it has ended. */
export async function serve({ store, kernels = store, args = [], env = {} }) {
  const p = spawn(program, ['serve', '--port', '0', '--store', store, '--kernels', kernels, ...args], { cwd: fileURLToPath(new URL('..', import.meta.url)), env: { ...process.env, ...env }, stdio: ['ignore', 'pipe', 'ignore'] });
  let said = '';
  const url = await new Promise((resolve, reject) => {
    p.on('error', () => reject(new Error('no target/release/subimago: run `cargo build --release -p subimago-cli`')));
    p.on('exit', (code) => reject(new Error(`subimago serve ended with ${code}`)));
    p.stdout.on('data', (d) => {
      said += d;
      const m = /http:\/\/[0-9.]+:\d+/.exec(said);
      if (m) resolve(m[0]);
    });
  });
  return { url, stop: async () => { if (p.exitCode === null && p.signalCode === null) { p.kill(); await once(p, 'exit'); } } };
}
