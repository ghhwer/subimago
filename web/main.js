const $ = (id) => document.getElementById(id);
const term = new Terminal({ convertEol: false, cursorBlink: true, fontFamily: 'ui-monospace, Menlo, Consolas, monospace', fontSize: 14, theme: { background: '#0e1116' } });
const fit = new FitAddon.FitAddon();
term.loadAddon(fit);
term.open($('term'));
fit.fit();
addEventListener('resize', () => fit.fit());

let worker = null;
const enc = new TextEncoder();

function setStatus(text, err = false) {
  $('status').textContent = text;
  $('status').classList.toggle('err', err);
}

function setRunning(on) {
  $('boot').disabled = $('demo').disabled = on;
  $('stop').disabled = !on;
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
      setStatus(`${m.state} · ${(m.instret / 1e6).toFixed(1)}M instr · ${mips} MIPS`);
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

$('boot').onclick = async () => {
  try {
    setStatus('loading…');
    const [wasm, kernel, initrd] = await Promise.all([
      fetchBytes('subimago.wasm'),
      (await fileBytes($('kernel'))) ?? fetchBytes('guest/Image'),
      (await fileBytes($('initrd'))) ?? fetchBytes('guest/initramfs.cpio.gz').catch(() => null),
    ]);
    spawn({
      msg: { type: 'start', wasm, kernel, initrd, cmdline: $('cmdline').value, ramMib: 256 },
      transfer: [wasm, kernel, ...(initrd ? [initrd] : [])],
    });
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

$('stop').onclick = () => { stop(); setStatus('stopped'); };

// Keyboard -> UART. xterm gives us the exact byte sequences a terminal would send.
term.onData((s) => {
  if (worker) {
    const data = enc.encode(s);
    worker.postMessage({ type: 'input', data }, [data.buffer]);
  }
});
term.focus();
