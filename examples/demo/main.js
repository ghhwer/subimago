import { Machine, Remote, hasMemory64, keptReleases, dropReleases, savedSecrets, saveSecret, deleteSecret, secretFromFile, coresProblem } from '../../sdk/index.js';
import { all as everyVersion } from './releases-panel.js';
import './secrets-panel.js';
import './changes-panel.js';
import './telemetry-panel.js';
import { Terminals } from './terminals.js';

const $ = (id) => document.getElementById(id);
const terminals = new Terminals($('terms'), $('panes'));
// The views: the machine (set up before boot, a console after), and secrets.
function showView(name) {
  for (const v of ['machine', 'secrets']) {
    $(`view-${v}`).classList.toggle('active', v === name);
    $(`tab-${v}`).setAttribute('aria-selected', String(v === name));
  }
}
function showScreen(name) {
  for (const s of ['setup', 'console']) $(s).classList.toggle('active', s === name);
  if (name === 'console') { terminals.fit(); terminals.focus(); }
}
$('tab-machine').onclick = () => showView('machine');
$('tab-secrets').onclick = () => { loadSecrets(); showView('secrets'); };
addEventListener('resize', () => terminals.fit());
// Its room also changes without the window: the strip below wraps as chips are added.
if (globalThis.ResizeObserver) new ResizeObserver(() => terminals.fit()).observe($('panes'));

const app = document.querySelector('main'); // every panel's events end up here
const picker = $('picker'), changesView = $('changes'), secretsView = $('secrets');
const options = new URLSearchParams(location.search); // ?wasm64, ?nojit, ?netprivate
// Where the `subimago-server` is that has the releases and the network. This page comes from somewhere else.
const server = new Remote((await fetch('config.json').then((r) => r.json())).server);

let machine = null;
let running = false;

function setStatus(text, err = false) {
  $('status').textContent = text;
  $('status').classList.toggle('err', err);
}

function setRunning(on) {
  running = on;
  $('boot').disabled = on;
  $('stop').disabled = !on;
  if (!on) terminals.detach();
  $('again').hidden = on || !$('console').classList.contains('active');
  renderSide();
}

// ---- the side panels: they only mean something while a machine is up ----
let openPanel = null; // 'machine' (performance) or 'changes'; remembered from one boot to the next
let sampling = false; // the machine is sending samples
function renderSide() {
  for (const [id, toggle] of [['machine', 'machinetoggle'], ['changes', 'changestoggle']]) {
    const shown = running && openPanel === id;
    $(id).hidden = !shown;
    $(toggle).disabled = !running;
    $(toggle).setAttribute('aria-pressed', String(shown));
  }
  const want = running && openPanel === 'machine';
  if (want !== sampling) machine?.watch(want);
  sampling = want && !!machine;
  terminals.fit();
}
function toggleSide(id) {
  if (!running) return; // locked until a machine is up
  openPanel = openPanel === id ? null : id;
  renderSide();
  if (openPanel === 'changes') askChanges();
}
$('machinetoggle').onclick = () => toggleSide('machine');
$('changestoggle').onclick = () => toggleSide('changes');

// The build the last machine got, for the feature strip. The 32-bit one is 12-20% faster than the 64-bit one, so that is
// used only for 2 GiB of guest memory or more, or when `?wasm64` asks for it.
let build = { file: null, why: '' };
const WHY = {
  default: 'faster; ?wasm64 for the 64-bit build',
  asked: 'asked for by ?wasm64',
  memory: 'for 2 GiB of memory or more',
  cores: 'shared memory, for several cores at once',
  'no-memory64': 'this browser has no memory64',
  'not-built': 'subimago64.wasm not built (make web)',
};

// ---- feature strip: what this page is actually running ----
const feat = { runtime: null, jit: null }; // runtime: sent by the machine once it exists
function chip(name, value, state = '', title = '') {
  const el = document.createElement('span');
  el.className = `chip ${state}`;
  if (title) el.title = title;
  el.append(name, ' ');
  const b = document.createElement('b');
  b.textContent = value;
  el.append(b);
  return el;
}
function renderFeatures() {
  const r = feat.runtime, network = machine?.network;
  const chips = [];
  const m64 = hasMemory64();
  chips.push(chip('engine memory64', m64 ? 'yes' : 'no', m64 ? 'on' : 'off', 'whether this browser can run the 64-bit build'));
  if (r) {
    chips.push(chip('release', `${machine.release.name}@${machine.release.version}`, 'on'));
    chips.push(chip('guest memory', `${r.bits}-bit`, r.bits === 64 ? 'on' : 'off', `${build.file}${build.why ? ` (${build.why})` : ''}: ${r.bits === 64 ? 'RAM can exceed 4 GiB' : 'RAM limited to under 4 GiB'}`));
    chips.push(chip('RAM', r.ramMib >= 1024 ? `${(r.ramMib / 1024).toFixed(1)} GiB` : `${r.ramMib} MiB`));
    chips.push(chip('cores', `${r.cores}`, r.cores > 1 ? 'on' : ''));
    const j = feat.jit;
    chips.push(chip('JIT', r.jit ? (j ? `on · ${j.blocks} blocks · ${(j.bytes / 1024).toFixed(0)} KiB` : 'on') : r.jitWhy === 'off' ? 'off (?nojit)' : r.jitWhy ?? 'off', r.jit ? 'on' : 'off', 'hot blocks compiled to wasm'));
    chips.push(chip('firmware', 'built-in', 'on', 'the emulator answers firmware calls (PSCI: starting cores, shutdown)'));
    chips.push(chip('root', 'layered 9p', 'on', 'layered content-addressed filesystem over virtio-9p'));
    chips.push(chip('network', network ? 'on' : 'none', network ? 'on' : '', network ? `through ${network}` : 'no network card: the guest cannot reach anything'));
    chips.push(chip('files', $('load').value === 'ahead' ? 'loaded ahead' : 'streamed as needed', 'on'));
  } else {
    chips.push(chip('build', build.file ?? (m64 && options.has('wasm64') ? 'subimago64.wasm' : 'subimago.wasm'), '', build.why));
    chips.push(chip('JIT', options.has('nojit') ? 'off (?nojit)' : 'on at boot', options.has('nojit') ? 'off' : 'on'));
  }
  if (build.why && !r) chips.push(chip('note', build.why, 'off'));
  $('features').replaceChildren(...chips);
}
renderFeatures();

// ---- health: the machine depends on several services; one indicator says whether they are all there ----
const SERVICES = [['releasestate', 'releases'], ['networkstate', 'network']];
function setService(id, text, state, title = '') {
  const el = $(id);
  el.className = `chip ${state}`;
  el.textContent = text;
  el.title = title;
  // Without releases nothing boots; without the network a machine still runs.
  const failed = SERVICES.filter(([s]) => $(s).classList.contains('bad')).map(([, name]) => name);
  const down = failed.includes('releases'), waiting = $('releasestate').textContent === 'checking';
  const sum = $('healthsummary');
  sum.className = `chip ${down ? 'bad' : failed.length ? 'off' : waiting ? '' : 'on'}`;
  sum.textContent = down ? `services down: ${failed.join(', ')}` : failed.length ? `degraded: ${failed.join(', ')}` : waiting ? 'checking services' : 'services ok';
}
async function checkServices() {
  try {
    await server.releases();
    setService('releasestate', 'up', 'on');
  } catch (e) {
    setService('releasestate', e.status ? `error ${e.status}` : 'unreachable', 'bad');
  }
}
setInterval(() => { checkServices(); checkNetwork(); }, 5000);

// ---- the network ----
//
// A machine has none unless its app asks: the SDK leaves it off. This app asks for one, unless the user turns it off.
const NETWORK = 'subimago.network';
$('network').checked = localStorage.getItem(NETWORK) !== 'off';
let networkFound = false;
let accepted = null; // the token last let in: a session is only tried when it is new
let networkChecks = 0;
/** Whether the server gives this app's machines a network, shown among the services. */
async function checkNetwork() {
  const mine = ++networkChecks, token = $('token').value, url = `${server.url}relay/v1`;
  const show = (found, text, state, title) => {
    if (mine !== networkChecks) return; // changed while we were asking
    networkFound = found;
    if (!found) accepted = null;
    setService('networkstate', text, state, title);
  };
  if (!$('network').checked) return show(false, 'off', '', 'turned off under Boot options: the machine will have no network card');
  try {
    const health = await fetch(`${url}/health`);
    if (health.status === 404) return show(false, 'not offered', 'bad', 'the server was started without a network');
    if (health.ok && accepted !== token) {
      // Health needs no token, so open a session once to see that we are let in.
      const headers = token ? { Authorization: `Bearer ${token}` } : {};
      const r = await fetch(`${url}/session`, { method: 'POST', headers });
      if (!r.ok) return show(false, r.status === 401 ? 'token refused' : r.status === 403 ? 'not for this app' : `error ${r.status}`, 'bad', await r.text());
      fetch(`${url}/session/${(await r.json()).id}`, { method: 'DELETE', headers }).catch(() => {});
      accepted = token;
    }
    show(health.ok, health.ok ? 'up' : `error ${health.status}`, health.ok ? 'on' : 'bad', 'a machine booted now gets a network');
  } catch {
    show(false, 'unreachable', 'bad', `nothing answers at ${url}`);
  }
}
$('network').onchange = () => { localStorage.setItem(NETWORK, $('network').checked ? 'on' : 'off'); return checkNetwork(); };
$('token').onchange = checkNetwork;

// ---- the releases: what the server offers to boot. The page adds nothing of its own. ----
const RELEASE = 'subimago.release';
let releases = null;  // from the server
let chosen = localStorage.getItem(RELEASE); // 'acme/python@0.1.0'
let release = null;   // the chosen one, from server.release()
let lastStatus = null; // previous status report from the machine, for the current speed

async function loadReleases() {
  releases = await server.releases();
  picker.releases = releases;
  const offered = everyVersion(releases);
  // One that is gone from the server is not taken for another version without the user seeing it: the picker shows which.
  await choose(offered.includes(chosen) ? chosen : offered[0] ?? null);
}

/** Get the chosen release. `dev` may be another one each time. */
async function choose(which) {
  picker.chosen = chosen = which;
  release = null;
  const got = which && await server.release(which);
  if (chosen !== which) return; // another was picked while this waited
  release = got;
  // What was typed or saved is for one release of one server: another one does not get it.
  if (got && scopeOf(got) !== secretsOf) {
    secretsOf = scopeOf(got);
    typed.clear();
    saved = new Map();
  }
  renderParams();
  await loadSecrets();
}

app.addEventListener('release-use', async ({ detail: { which } }) => {
  localStorage.setItem(RELEASE, which);
  await choose(which).catch((e) => setStatus(e.message, true));
});
app.addEventListener('refresh-releases', () => loadReleases().catch((e) => setStatus(e.message, true)));

// ---- secrets: the values for the release's templates ----
//
// Typed ones stay in this page's memory; those the user saves are kept in this browser (local.js) for the release of that server
// they were saved for. Both go to the machine at boot, and never to the server.

const typed = new Map(); // name -> string, or bytes from a file. Goes before a saved one
let saved = new Map();   // the same, from this browser
let unassigned = new Map(); // saved by name only: given to a release only when the user says so
let secretsOf = '';      // the server and release name that `typed` and `saved` are of
let asked = '';          // what is on screen, so that typing is not disturbed by a refresh
const scopeOf = (r) => `${r.server} ${r.name}`;
const neededParams = () => release?.secrets ?? [];
const hasSecret = (name) => typed.has(name) || saved.has(name);
const secrets = () => Object.fromEntries([...saved, ...typed]); // the machine gets only those its release asks for

async function loadSecrets() {
  const of = release;
  const all = await savedSecrets();
  const mine = of ? await savedSecrets(of) : new Map();
  if (of !== release) return; // another was picked while this waited
  saved = mine;
  unassigned = new Map(all.filter((s) => !s.release).map((s) => [s.name, s.value]));
  secretsView.secrets = all.map(({ name, release }) => ({ name, release }));
  secretsView.release = of;
  renderParams();
}

async function keepSecret(name, value, of) {
  await saveSecret(name, value, of);
  if (scopeOf(of) === secretsOf) typed.delete(name); // the saved one is the same, or newer
  asked = '';         // so that the field shows it, also when it replaced another
  await loadSecrets();
}

function renderParams() {
  const names = neededParams(), of = release;
  const now = `${secretsOf} ${names.map((n) => `${n} ${saved.has(n)} ${unassigned.has(n)}`).join()}`;
  if (now === asked) return;
  asked = now;
  $('params').hidden = !names.length;
  const el = (tag, props, ...kids) => { const e = Object.assign(document.createElement(tag), props); e.append(...kids); return e; };
  $('params').replaceChildren(el('span', { textContent: 'Secrets for this release:', title: 'Files in it are completed with these values, and the machine can read them. They are never sent to the server.' }), ...names.map((name) => {
    const v = typed.get(name);
    const unset = saved.has(name) ? 'saved' : '';
    const input = el('input', { type: 'password', autocomplete: 'off', value: typeof v === 'string' ? v : '', placeholder: v && typeof v !== 'string' ? 'from a file' : unset });
    input.dataset.param = name;
    if (unset) input.title = `the ${name} saved under Secrets is used; type here to use another value this time`;
    const keep = (value) => keepSecret(name, value, of).then(() => setStatus(`saved ${name} in this browser for ${of.name}`), (e) => setStatus(`could not save ${name}: ${e.message}`, true));
    const save = el('button', { type: 'button', className: 'secondary', textContent: 'Save', disabled: !v, title: `keep this value in this browser, for ${of.name} from this server` });
    save.onclick = () => keep(typed.get(name));
    let reuse = '';
    if (!saved.has(name) && unassigned.has(name)) {
      reuse = el('button', { type: 'button', className: 'secondary', textContent: 'Use the one saved by name', title: `give the ${name} saved before to ${of.name}, and keep it for this release` });
      reuse.onclick = () => keep(unassigned.get(name));
    }
    input.oninput = () => { if (input.value) typed.set(name, input.value); else typed.delete(name); input.placeholder = unset; save.disabled = !input.value; };
    const file = el('input', { type: 'file', title: `read ${name} from a file (for keys of several lines)` });
    file.onchange = async () => {
      if (!file.files[0]) return;
      const scope = secretsOf, bytes = await secretFromFile(file.files[0]);
      if (scope !== secretsOf) return; // another release was picked while it was read
      if (!bytes.length) return setStatus(`the file for ${name} is empty`, true);
      typed.set(name, bytes);
      input.value = '';
      input.placeholder = `from ${file.files[0].name}`;
      save.disabled = false;
    };
    return el('label', {}, name, input, file, save, reuse);
  }));
}

app.addEventListener('secret-save', async ({ detail: { name, value, release: of } }) => {
  try {
    await keepSecret(name, typeof value === 'string' ? value : await secretFromFile(value), of);
    secretsView.notice = { kind: 'info', text: `Saved ${name} for ${of.name}.` };
  } catch (e) {
    setStatus(`not saved: ${e.message}`, true); // a notice would redraw the form and lose what was typed
  }
});
app.addEventListener('secret-delete', async ({ detail: { name, release: of } }) => {
  if (!confirm(`Delete the secret ${name}${of ? ` of ${of.name}` : ''} from this browser?`)) return;
  try {
    await deleteSecret(name, of);
    secretsView.notice = null;
    await loadSecrets();
  } catch (e) {
    setStatus(`could not delete ${name}: ${e.message}`, true);
  }
});

// ---- copies of releases in this browser ----

let keeping = null; // AbortController while a release is downloaded

const refreshKept = async () => { picker.kept = await keptReleases(); };

app.addEventListener('release-keep', async ({ detail: { which } }) => {
  if (keeping) return;
  keeping = new AbortController();
  const { signal } = keeping;
  picker.keeping = { which, done: 0, total: 0 };
  try {
    navigator.storage?.persist?.().catch(() => {}); // or the browser may drop it when space is short
    await (await server.release(which)).keep({ signal, progress: (done, total) => { picker.keeping = { which, done, total }; } });
    setStatus(`${which} is in this browser`);
  } catch (e) {
    setStatus(signal.aborted ? 'cancelled: what arrived is kept' : `not kept: ${e.message}`, !signal.aborted);
  }
  keeping = null;
  await refreshKept();
  picker.keeping = null;
});
app.addEventListener('keep-cancel', () => keeping?.abort());
app.addEventListener('release-drop', async ({ detail: { name, version } }) => {
  try { await dropReleases([{ name, version }]); } catch (e) { setStatus(`could not remove the copy: ${e.message}`, true); }
  await refreshKept();
});

/** The answers arrive as events (see watchMachine), and so do failures. */
const askChanges = () => machine?.changes().catch(() => {});
app.addEventListener('refresh-changes', askChanges);

// ---- the machine ----

/** Say before Boot is pressed that it will fail, where it cannot be missed. */
function warnCores() {
  const text = +$('cores').value > 1 ? coresProblem() : null;
  $('coreswarning').textContent = text ?? '';
  $('coreswarning').hidden = !text;
}

// Remembered from one visit to the next. A value that is not (or no longer) offered gives the first choice.
for (const id of ['cores', 'ram', 'disk', 'load']) {
  const key = `subimago.${id}`, saved = localStorage.getItem(key);
  if ([...$(id).options].some((o) => o.value === saved)) $(id).value = saved;
  $(id).onchange = () => { localStorage.setItem(key, $(id).value); warnCores(); };
}
warnCores();

/** Show what a machine that was just started says. */
function watchMachine() {
  lastStatus = null;
  machine.on('telemetry', (m) => $('machine').push(m));
  machine.on('features', (m) => { feat.runtime = m; renderFeatures(); });
  machine.on('status', (m) => {
    if (m.jit && (feat.jit?.blocks !== m.jit.blocks)) { feat.jit = m.jit; renderFeatures(); }
    // Speed since the last report, not since boot: an average over idle time says nothing.
    const dt = m.ms - (lastStatus?.ms ?? 0);
    const speed = m.state === 'running' && dt > 0 ? ` · ${((m.instret - (lastStatus?.instret ?? 0)) / dt / 1000).toFixed(1)} MIPS` : '';
    lastStatus = m;
    const net = m.fetchedBytes ? ` · ${(m.fetchedBytes / 1024).toFixed(0)} KiB streamed` : '';
    setStatus(`${m.state} · ${(m.instret / 1e6).toFixed(1)}M instr${speed}${net}`);
  });
  machine.on('changes', (m) => { changesView.changes = m.changes; });
  machine.on('exit', (m) => {
    setStatus(m.reboot ? 'guest rebooted' : `guest exited (${m.code})`);
    setRunning(false);
  });
  machine.on('error', (m) => {
    setStatus(m.message, true);
    terminals.say(m.message, 31);
    setRunning(false);
  });
}

/** Give the screen to a machine that was just started. */
function show(started) {
  stop();
  machine = started;
  watchMachine();
  build = { file: machine.build.file, why: WHY[machine.build.why] };
  changesView.changes = null;
  $('machine').reset();
  $('machine').releaseBytes = machine.release.bytes;
  showView('machine');
  showScreen('console');
  setRunning(true);
  terminals.attach(machine); // once it can be seen, so that the terminals open at the right size
}

function stop() {
  machine?.stop();
  machine = null;
  sampling = false;
  feat.runtime = feat.jit = null;
  renderFeatures();
  setRunning(false);
}

$('boot').onclick = async () => {
  try {
    setStatus('loading…');
    await loadReleases();
    if (!release) return setStatus('the server has no releases: `subimago push` in a project sends one', true);
    await loadSecrets(); // another tab may have changed them
    const missing = neededParams().filter((n) => !hasSecret(n));
    if (missing.length) {
      $('params').querySelector(`[data-param="${missing[0]}"]`)?.focus();
      return setStatus(`enter a value for ${missing.join(', ')}`, true);
    }
    await checkNetwork();
    show(await Machine.boot({
      release, secrets: secrets(), cores: +$('cores').value, memoryMib: +$('ram').value, spaceMib: +$('disk').value, cmdline: $('cmdline').value,
      network: networkFound && { token: $('token').value || undefined, allowPrivate: options.has('netprivate') },
      loadAhead: $('load').value === 'ahead', jit: !options.has('nojit'), wide: options.has('wasm64'),
    }));
    setStatus('booting…');
  } catch (e) {
    setStatus(e.message, true);
  }
};

const setUp = () => { showScreen('setup'); $('again').hidden = true; };
$('stop').onclick = () => { stop(); setStatus('stopped'); setUp(); };
$('again').onclick = setUp;

// ---- start ----
(async () => {
  await loadSecrets();
  try {
    await loadReleases();
  } catch (e) {
    setStatus(`the server does not say what can be booted (${e.message})`, true);
  }
  refreshKept();
  checkServices();
  checkNetwork();
  terminals.fit();
})();
