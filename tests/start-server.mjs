// Starts the real subimago-server for a test, in a folder of its own unless `--data` names one: { url (without a slash at the end),
// data, token (for pushing), pid, stop, said() }, or null if it is not built. Also makes releases to push to it, without the command line.
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { existsSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';

export const SERVER = new URL('../target/debug/subimago-server', import.meta.url).pathname;
export const sha = (b) => createHash('sha256').update(b).digest('hex');
const { SUBIMAGO_SERVER_DATA, SUBIMAGO_NETWORK_TOKEN, SUBIMAGO_PUSH_TOKEN, ...env } = process.env; // yours are not the tests'

/** Run it to its end: { status, stdout, stderr }. */
export const runServer = (...args) => spawnSync(SERVER, args, { env, encoding: 'utf8' });

export async function startServer(...args) {
  if (!existsSync(SERVER)) return null;
  let data = args.includes('--data') ? args[args.indexOf('--data') + 1] : null, token = null;
  const own = !data;
  if (own) {
    data = mkdtempSync(`${tmpdir()}/subimago-server-`);
    args.push('--data', data);
    token = runServer('init', '--data', data).stdout.trim();
  }
  const tidy = () => { if (own) rmSync(data, { recursive: true, force: true }); };
  const p = spawn(SERVER, ['serve', '--listen', '127.0.0.1:0', ...args], { env, stdio: ['ignore', 'pipe', 'pipe'] });
  let out = '', err = '';
  p.stderr.on('data', (d) => { err += d; });
  const url = await new Promise((resolve, reject) => {
    p.stdout.on('data', (d) => { out += d; const m = /(http:\/\/\S+)\/ /.exec(out); if (m) resolve(m[1]); });
    p.on('close', (code) => { tidy(); reject(new Error(`subimago-server ended with ${code}: ${err}`)); });
  });
  await new Promise((r) => setTimeout(r, 50)); // for what it said on the other pipe
  return { url, data, token, pid: p.pid, said: () => err, stop: async () => { if (p.exitCode === null) { const ended = once(p, 'exit'); p.kill(); await ended; } tidy(); } };
}

const bytes = (x) => Buffer.from(x);

/**
 * A release: { text, files }, with `files` a Map(digest -> bytes) of all it refers to. `layers`: for each, base first, the lines of its
 * entries. In them, `{some text}` stands for the length and the chunk of that text: `F etc/a 644 0 0 0 {hello}`.
 */
export function makeRelease({ name = 'acme/python', version = '0.1.0', kernel = 'a kernel', initramfs = 'an initramfs', layers = [['D etc 755 0 0 0']], data = [], secrets = [] } = {}) {
  const files = new Map(), add = (b) => { files.set(sha(b), bytes(b)); return sha(b); };
  const digests = [];
  for (const lines of layers) {
    const on = digests.length ? sha(`subimago-stack 1\n${digests.map((d) => `${d}\n`).join('')}`) : '-';
    const text = lines.map((l) => `${l.replace(/\{(.*)\}$/s, (_, t) => `${bytes(t).length} ${add(t)}:${bytes(t).length}`)}\n`).join('');
    digests.push(add(`subimago-layer 1\nbuilt_on ${on}\nsealed 0\n${text}`));
  }
  const file = (what, b) => `${what} ${add(b)} ${bytes(b).length}\n`;
  const text = `subimago-release 1\nname ${name}\nversion ${version}\n${file('kernel', kernel)}${file('initramfs', initramfs)}`
    + `${digests.map((d) => `layer ${d}\n`).join('')}${data.map((d) => `data ${d}\n`).join('')}${secrets.map((s) => `secret ${s}\n`).join('')}`;
  return { name, version, text, files, layers: digests };
}

/** Files as they are sent, in both directions. */
export const pack = (all) => Buffer.concat(all.flatMap((b) => { const n = Buffer.alloc(4); n.writeUInt32LE(bytes(b).length); return [Buffer.from(sha(b), 'hex'), n, bytes(b)]; }));

/** One request of a push. */
export const pushTo = (server, method, path, body, headers = {}) => fetch(`${server.url}/push/${path}`, { method, body, headers: { Authorization: `Bearer ${server.token}`, ...headers } });
export const putRelease = (server, r) => pushTo(server, 'PUT', `releases/${r.name}/${r.version}`, r.text);

/** All of a push. */
export async function push(server, made) {
  const sent = await pushTo(server, 'POST', 'blobs', pack([...made.files.values()]));
  const r = await putRelease(server, made);
  if (!sent.ok || !r.ok) throw new Error(`not pushed: ${sent.status} ${r.status} ${await r.text()}`);
  return made;
}
