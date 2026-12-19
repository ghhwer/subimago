const $ = (id) => document.getElementById(id);
const term = new Terminal({ convertEol: false, cursorBlink: true, fontFamily: 'ui-monospace, Menlo, Consolas, monospace', fontSize: 14, theme: { background: '#0e1116' } });
const fit = new FitAddon.FitAddon();
term.loadAddon(fit);
term.open($('term'));
fit.fit();
addEventListener('resize', () => fit.fit());

let worker = null;
let known = []; // hex digests of blobs the page already holds (so a commit only returns new ones)
let committed = []; // layers committed in this page, newest last
const enc = new TextEncoder();

function setStatus(text, err = false) {
  $('status').textContent = text;
  $('status').classList.toggle('err', err);
}

function setRunning(on) {
  $('boot').disabled = $('demo').disabled = on;
  $('stop').disabled = !on;
  if (!on) $('commit').disabled = true;
}

async function fetchBytes(url) {
  const r = await fetch(url);
  if (!r.ok) throw new Error(`${url}: ${r.status} ${r.statusText}`);
  return r.arrayBuffer();
}

const fileBytes = async (input) => (input.files[0] ? input.files[0].arrayBuffer() : null);

function spawn(first) {
  stop();
  term.reset();
  worker = new Worker('worker.js', { type: 'module' });
  worker.onmessage = ({ data: m }) => {
    if (m.type === 'output') term.write(m.data);
    else if (m.type === 'status') {
      const mips = m.ms > 0 ? (m.instret / m.ms / 1000).toFixed(1) : '0';
      const net = m.fetchedBytes ? ` · ${(m.fetchedBytes / 1024).toFixed(0)} KiB streamed` : '';
      setStatus(`${m.state} · ${(m.instret / 1e6).toFixed(1)}M instr · ${mips} MIPS${net}`);
    } else if (m.type === 'commit') {
      if (!m.digest) return setStatus('nothing changed since boot: no layer to commit');
      known.push(...m.blobs.map((b) => b.digest));
      committed.push({ digest: m.digest, blobs: m.blobs });
      const kib = Math.round(m.blobs.reduce((n, b) => n + b.bytes.length, 0) / 1024);
      setStatus(`committed layer ${m.digest.slice(0, 12)}… (${m.blobs.length} new blobs, ${kib} KiB)`);
      term.writeln(`\r\n\x1b[36msubimago: committed layer ${m.digest}\x1b[0m`);
      console.log('committed layer', m.digest, committed.at(-1));
    } else if (m.type === 'exit') {
      setStatus(m.reboot ? 'guest rebooted' : `guest exited (${m.code})`);
      setRunning(false);
    } else if (m.type === 'error') {
      setStatus(m.message, true);
      term.writeln(`\r\n\x1b[31m${m.message}\x1b[0m`);
      setRunning(false);
    }
  };
  worker.onerror = (e) => { setStatus(e.message || 'worker failed', true); setRunning(false); };
  setRunning(true);
  worker.postMessage(first.msg, first.transfer);
}

function stop() {
  worker?.terminate();
  worker = null;
  setRunning(false);
}

const HEX = /[0-9a-f]{64}/g;

/** Fetch the layer manifests only. File data is streamed later, chunk by chunk, as the guest touches it.
 *  The module re-hashes whatever arrives, so a wrong blob is never accepted for a digest. */
const fetchManifests = (digests) => Promise.all(digests.map((d) => fetchBytes(`guest/store/${d}`)));

$('boot').onclick = async () => {
  try {
    setStatus('loading…');
    // A layered root exists when `make layer` has produced a base digest and the user didn't pick their own initramfs.
    const own = await fileBytes($('initrd'));
    const baseText = own ? null : await fetch('guest/base.digest').then((r) => (r.ok ? r.text() : null)).catch(() => null);
    const base = baseText?.match(HEX)?.[0];
    const layers = ($('layers').value.match(HEX) ?? []);
    const fs = base ? { base, layers, blobs: await fetchManifests([base, ...layers]), storeUrl: 'guest/store/' } : null;
    known = [];
    const [wasm, kernel, initrd] = await Promise.all([
      fetchBytes('subimago.wasm'),
      (await fileBytes($('kernel'))) ?? fetchBytes('guest/Image'),
      own ?? fetchBytes(fs ? 'guest/initramfs-9p.cpio.gz' : 'guest/initramfs.cpio.gz').catch(() => null),
    ]);
    spawn({
      msg: { type: 'start', wasm, kernel, initrd, cmdline: $('cmdline').value, ramMib: 256, fs },
      transfer: [wasm, kernel, ...(initrd ? [initrd] : [])],
    });
    $('commit').disabled = !fs;
    setStatus('booting…');
  } catch (e) {
    setStatus(`${e.message}. Run \`make linux\` or choose files.`, true);
  }
};

$('demo').onclick = async () => {
  try {
    const [wasm, program] = await Promise.all([fetchBytes('subimago.wasm'), fetchBytes('demo/hello.bin')]);
    spawn({ msg: { type: 'demo', wasm, program, supervisor: false, ramMib: 16 }, transfer: [wasm, program] });
  } catch (e) {
    setStatus(`${e.message}. Run \`make baremetal\` first.`, true);
  }
};

$('commit').onclick = () => worker?.postMessage({ type: 'commit', known });

$('stop').onclick = () => { stop(); setStatus('stopped'); };

// Keyboard -> UART. xterm gives us the exact byte sequences a terminal would send.
term.onData((s) => {
  if (worker) {
    const data = enc.encode(s);
    worker.postMessage({ type: 'input', data }, [data.buffer]);
  }
});
term.focus();
