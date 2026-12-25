// <subimago-telemetry>: what makes the machine tick. The worker posts running totals twice a
// second (see worker.js); this keeps a minute of them and draws rates, shares and maps.

const HISTORY = 120; // samples (one minute)

// Categorical slots of the reference palette, dark surface; idle is deliberately neutral.
const TIME = [
  ['run', 'running guest code', '#338ced'],
  ['compile', 'installing JIT modules', '#e76624'],
  ['fetch', 'waiting for disk data', '#00a888'],
  ['other', 'worker overhead', '#d28e05'],
  ['idle', 'idle', '#30363d'],
];
const MEM = [
  ['ram', 'guest RAM', '#338ced'],
  ['cache', 'block cache', '#e76624'],
  ['store', 'layer data', '#00a888'],
  ['rest', 'everything else', '#d28e05'],
];

const bytes = (n) => (n >= 2 ** 30 ? `${(n / 2 ** 30).toFixed(2)} GiB` : n >= 2 ** 20 ? `${(n / 2 ** 20).toFixed(1)} MiB` : n >= 1024 ? `${(n / 1024).toFixed(1)} KiB` : `${Math.round(n)} B`);
const count = (n) => (n >= 1e9 ? `${(n / 1e9).toFixed(2)}G` : n >= 1e6 ? `${(n / 1e6).toFixed(1)}M` : n >= 1e4 ? `${(n / 1e3).toFixed(1)}k` : `${Math.round(n)}`);
// An idle guest still runs a little (timer ticks): do not round that down to a flat 0.
const rate = (n) => n.toFixed(n < 1 ? 2 : n < 10 ? 1 : 0);
const pct = (n) => `${(100 * n).toFixed(n > 0 && n < 0.1 ? 1 : 0)}%`;

function el(tag, props = {}, ...children) {
  const e = document.createElement(tag);
  Object.assign(e, props);
  e.append(...children);
  return e;
}

const STYLE = `
  :host { display: flex; flex-direction: column; min-height: 0; overflow-y: auto; border-left: 1px solid var(--line, #30363d); background: #161b22; color: #efefef; font: 12px/1.4 system-ui, sans-serif; padding: .6rem .8rem; }
  h2 { font-size: .72rem; text-transform: uppercase; letter-spacing: .08em; color: #9c9c9c; margin: 1rem 0 .4rem; }
  .tiles { display: grid; grid-template-columns: repeat(3, 1fr); gap: .4rem; }
  .tile { border: 1px solid #30363d; border-radius: 6px; padding: .3rem .5rem; min-width: 0; }
  .tile small { color: #9c9c9c; display: block; }
  .tile b { font-size: 1.15rem; font-weight: 600; white-space: nowrap; display: block; overflow: hidden; text-overflow: ellipsis; }
  .spark { margin: .45rem 0 0; }
  .spark header { display: flex; justify-content: space-between; color: #9c9c9c; }
  .spark header b { color: #efefef; font-weight: 600; font-variant-numeric: tabular-nums; }
  svg { display: block; width: 100%; height: 34px; border-bottom: 1px solid #30363d; }
  .cols { height: 56px; }
  .bar { display: flex; height: 10px; gap: 2px; border-radius: 4px; overflow: hidden; }
  .bar i { display: block; min-width: 0; }
  .legend { list-style: none; margin: .35rem 0 0; padding: 0; }
  .legend li { display: flex; gap: .4rem; align-items: center; }
  .legend i { width: 8px; height: 8px; border-radius: 2px; flex: none; }
  .legend span { color: #9c9c9c; flex: 1; }
  .legend b { font-weight: 600; font-variant-numeric: tabular-nums; }
  canvas { width: 100%; height: auto; image-rendering: pixelated; border: 1px solid #30363d; border-radius: 4px; }
  p { margin: .3rem 0; color: #9c9c9c; }
  table { width: 100%; border-collapse: collapse; font: 11px ui-monospace, monospace; }
  td { padding: .1rem 0; } td + td { text-align: right; color: #9c9c9c; }
`;

class Telemetry extends HTMLElement {
  constructor() {
    super();
    this.attachShadow({ mode: 'open' });
    this.stackBytes = 0; // file data in the running layer stack, set by the page
    this.reset();
  }

  reset() {
    this.history = [];
    this.last = null;
    this.shadowRoot.replaceChildren(el('style', { textContent: STYLE }), el('p', { textContent: 'Boot the machine to see what it is doing.' }));
    this.built = false;
  }

  /** One sample from the worker. */
  push(s) {
    const p = this.last;
    this.last = s;
    if (!p) return;
    const dt = (s.at - p.at) / 1000;
    if (dt <= 0.05) return;
    const d = (k) => s.stats[k] - p.stats[k];
    const instr = s.instret - p.instret;
    const time = Object.fromEntries(TIME.map(([k]) => [k, Math.max(0, s.time[k] - p.time[k])]));
    const total = Object.values(time).reduce((a, b) => a + b, 0) || 1;
    for (const k of Object.keys(time)) time[k] /= total;
    this.history.push({
      mips: instr / dt / 1e6,
      compiled: instr > 0 ? (s.stats.jitInstr - p.stats.jitInstr) / instr : 0,
      perEntry: d('jitEntries') > 0 ? d('jitInstr') / d('jitEntries') : 0,
      decodes: d('decodes') / dt,
      flushes: d('flushes') / dt,
      tlb: d('tlbMisses') / dt,
      exceptions: d('exceptions') / dt,
      interrupts: d('interrupts') / dt,
      requests: d('p9Requests') / dt,
      read: d('p9ReadBytes') / dt,
      write: d('p9WriteBytes') / dt,
      net: (s.fetches.bytes - p.fetches.bytes) / dt,
      netDown: s.net ? (s.net.received - (p.net?.received ?? 0)) / dt : 0,
      netUp: s.net ? (s.net.sent - (p.net?.sent ?? 0)) / dt : 0,
      relayRequests: s.net ? (s.net.requests - (p.net?.requests ?? 0)) / dt : 0,
      time,
    });
    if (this.history.length > HISTORY) this.history.shift();
    this.render(s);
  }

  // ---- building blocks: each is made once, then updated in place ----

  tile(label) {
    const b = el('b');
    this.grid.append(el('div', { className: 'tile' }, el('small', { textContent: label }), b));
    return (v) => { b.textContent = v; };
  }

  /** A one-series line over the last minute, with its current value and a hover readout. */
  spark(label, key, format) {
    const value = el('b');
    const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
    svg.setAttribute('viewBox', `0 0 ${HISTORY - 1} 34`);
    svg.setAttribute('preserveAspectRatio', 'none');
    svg.setAttribute('role', 'img');
    svg.setAttribute('aria-label', label);
    const area = document.createElementNS(svg.namespaceURI, 'path');
    area.setAttribute('fill', '#338ced22');
    const line = document.createElementNS(svg.namespaceURI, 'path');
    for (const [k, v] of [['fill', 'none'], ['stroke', '#338ced'], ['stroke-width', '2'], ['vector-effect', 'non-scaling-stroke']]) line.setAttribute(k, v);
    const cross = document.createElementNS(svg.namespaceURI, 'line');
    for (const [k, v] of [['stroke', '#9c9c9c'], ['y1', '0'], ['y2', '34'], ['vector-effect', 'non-scaling-stroke'], ['visibility', 'hidden']]) cross.setAttribute(k, v);
    svg.append(area, line, cross);
    let hover = null; // index into history
    const update = () => {
      const h = this.history, off = HISTORY - h.length;
      const max = Math.max(...h.map((x) => x[key]), 1e-9);
      const pts = h.map((x, i) => `${off + i},${(32 - (x[key] / max) * 30).toFixed(1)}`);
      line.setAttribute('d', pts.length ? `M${pts.join('L')}` : '');
      area.setAttribute('d', pts.length ? `M${off},34L${pts.join('L')}L${HISTORY - 1},34Z` : '');
      const i = hover === null ? h.length - 1 : Math.min(h.length - 1, Math.max(0, hover - off));
      value.textContent = h.length ? `${format(h[i][key])}${hover === null ? ` · peak ${format(max)}` : ` · ${((h.length - 1 - i) / 2).toFixed(0)}s ago`}` : '';
      cross.setAttribute('visibility', hover === null ? 'hidden' : 'visible');
      cross.setAttribute('x1', off + i);
      cross.setAttribute('x2', off + i);
    };
    svg.addEventListener('pointermove', (e) => {
      const r = svg.getBoundingClientRect();
      hover = Math.round(((e.clientX - r.left) / (r.width || 1)) * (HISTORY - 1));
      update();
    });
    svg.addEventListener('pointerleave', () => { hover = null; update(); });
    this.body.append(el('div', { className: 'spark' }, el('header', {}, el('span', { textContent: label }), value), svg));
    return update;
  }

  /** A legend whose rows carry the current value, so colour is never the only key. */
  legend(series) {
    const cells = {};
    const ul = el('ul', { className: 'legend' });
    for (const [k, name, color] of series) {
      cells[k] = el('b');
      const key = el('i');
      key.style.background = color;
      ul.append(el('li', {}, key, el('span', { textContent: name }), cells[k]));
    }
    this.body.append(ul);
    return cells;
  }

  /** A single proportional bar. */
  bar(series) {
    const bar = el('div', { className: 'bar' });
    const parts = series.map(([k, name, color]) => {
      const i = el('i', { title: name });
      i.style.background = color;
      bar.append(i);
      return [k, i];
    });
    this.body.append(bar);
    return (values) => {
      for (const [k, i] of parts) {
        i.style.flex = `${values[k] || 0} 1 0`;
        i.style.display = values[k] > 0 ? '' : 'none';
      }
    };
  }

  /** Host time, one stacked column per sample. */
  columns() {
    const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
    svg.setAttribute('class', 'cols');
    svg.setAttribute('viewBox', `0 0 ${HISTORY} 100`);
    svg.setAttribute('preserveAspectRatio', 'none');
    svg.setAttribute('role', 'img');
    svg.setAttribute('aria-label', 'share of host time over the last minute');
    const paths = TIME.map(([k, , color]) => {
      const p = document.createElementNS(svg.namespaceURI, 'path');
      p.setAttribute('fill', color);
      svg.append(p);
      return [k, p];
    });
    const tip = document.createElementNS(svg.namespaceURI, 'title');
    svg.append(tip);
    svg.addEventListener('pointermove', (e) => {
      const r = svg.getBoundingClientRect();
      const h = this.history[Math.floor(((e.clientX - r.left) / (r.width || 1)) * HISTORY) - (HISTORY - this.history.length)];
      tip.textContent = h ? TIME.map(([k, name]) => `${name}: ${pct(h.time[k])}`).join('\n') : '';
    });
    this.body.append(svg);
    return () => {
      const d = Object.fromEntries(TIME.map(([k]) => [k, '']));
      this.history.forEach((h, i) => {
        let y = 100;
        for (const [k] of TIME) {
          const height = h.time[k] * 100;
          if (height > 0.5) d[k] += `M${HISTORY - this.history.length + i},${y - height}h0.8v${height}h-0.8z`;
          y -= height;
        }
      });
      for (const [k, p] of paths) p.setAttribute('d', d[k]);
    };
  }

  heading(text) { this.body.append(el('h2', { textContent: text })); }

  note() {
    const p = el('p');
    this.body.append(p);
    return (t) => { p.textContent = t; };
  }

  build() {
    this.body = el('div');
    this.grid = el('div', { className: 'tiles' });
    this.body.append(this.grid, el('p', { textContent: 'Charts cover the last minute, newest at the right.' }));
    this.shadowRoot.replaceChildren(el('style', { textContent: STYLE }), this.body);
    const u = (this.ui = {});

    u.mips = this.tile('speed');
    u.share = this.tile('compiled');
    u.mem = this.tile('wasm memory');

    this.heading('CPU');
    u.sparks = [this.spark('guest MIPS', 'mips', rate)];
    this.body.append(el('p', { textContent: 'Where the worker’s time goes' }));
    u.cols = this.columns();
    u.time = this.legend(TIME);
    u.traps = this.note();
    u.sparks.push(
      this.spark('interrupts / s', 'interrupts', count),
      this.spark('exceptions and syscalls / s', 'exceptions', count),
      this.spark('TLB misses / s', 'tlb', count),
    );

    this.heading('JIT and block cache');
    u.sparks.push(
      this.spark('instructions run as compiled wasm', 'compiled', pct),
      this.spark('instructions per compiled call', 'perEntry', (v) => v.toFixed(1)),
      this.spark('blocks decoded / s', 'decodes', count),
      this.spark('cache flushes / s', 'flushes', count),
    );
    u.jit = this.note();
    u.cache = this.note();

    this.heading('Memory');
    u.membar = this.bar(MEM);
    u.memkey = this.legend(MEM);
    u.ramnote = this.note();
    u.canvas = el('canvas', { width: 32, height: 16 });
    u.canvas.addEventListener('pointermove', (e) => {
      if (!this.ram) return;
      const r = u.canvas.getBoundingClientRect();
      const i = Math.min(511, Math.max(0, Math.floor(((e.clientY - r.top) / r.height) * 16) * 32 + Math.floor(((e.clientX - r.left) / r.width) * 32)));
      const step = this.ram.totalBytes / 512;
      u.canvas.title = `guest RAM ${bytes(i * step)} – ${bytes((i + 1) * step)}: ${pct(this.ram.cells[i])} of pages hold data`;
    });
    this.body.append(u.canvas);

    this.heading('Network relay');
    u.relay = this.note();
    u.sparks.push(
      this.spark('received by the guest / s', 'netDown', bytes),
      this.spark('sent by the guest / s', 'netUp', bytes),
      this.spark('requests to the relay / s', 'relayRequests', rate),
    );
    u.connections = el('table');
    this.body.append(el('p', { textContent: 'Latest activity, newest first' }), u.connections);

    this.heading('Disk streaming');
    u.disk = this.note();
    u.streamed = this.bar([['got', 'downloaded', '#00a888'], ['left', 'not downloaded', '#30363d']]);
    u.sparks.push(
      this.spark('downloaded / s', 'net', bytes),
      this.spark('guest file requests / s', 'requests', count),
      this.spark('guest reads / s', 'read', bytes),
      this.spark('guest writes / s', 'write', bytes),
    );
    u.recent = el('table');
    this.body.append(el('p', { textContent: 'Latest downloads' }), u.recent);
    this.built = true;
  }

  render(s) {
    if (!this.built) this.build();
    const u = this.ui, h = this.history.at(-1), t = s.stats;
    u.mips(h.time.idle > 0.9 ? 'idle' : `${rate(h.mips)} MIPS`);
    u.share(s.jit ? pct(h.compiled) : 'JIT off');
    u.mem(bytes(s.wasmBytes));
    for (const update of u.sparks) update();
    u.cols();
    for (const [k] of TIME) u.time[k].textContent = pct(h.time[k]);
    u.traps(`${count(s.instret)} instructions since boot · ${count(t.exceptions)} exceptions · ${count(t.interrupts)} interrupts`);
    u.jit(s.jit
      ? `${count(s.jit.modules)} modules compiled (${bytes(s.jit.bytes)} of wasm) in ${s.jit.installMs.toFixed(0)} ms, ${s.jit.modules ? ((1000 * s.jit.installMs) / s.jit.modules).toFixed(0) : 0} µs each`
      : 'JIT off: everything is interpreted');
    u.cache(`Block cache: ${count(t.blocksLive)} live blocks, ${count(t.blocksCompiled)} of them compiled · ${count(t.decodes)} decodes, ${count(t.flushes)} flushes since boot`);

    this.ram = s.ram;
    const ramBytes = s.ram?.totalBytes ?? 0;
    const mem = { ram: ramBytes, cache: t.blockCacheBytes, store: t.storeBytes };
    mem.rest = Math.max(0, s.wasmBytes - mem.ram - mem.cache - mem.store);
    u.membar(mem);
    for (const [k] of MEM) u.memkey[k].textContent = bytes(mem[k]);
    if (s.ram) {
      u.ramnote(`Guest RAM map, low addresses first: ${bytes(s.ram.usedBytes)} of ${bytes(ramBytes)} holds non-zero data`);
      this.paint(u.canvas, s.ram.cells);
    }

    const n = s.net;
    u.relay(n
      ? `${n.open} open of ${count(n.connections)} connections (${count(n.failed)} failed) · ${count(n.udp)} UDP flows · ${count(n.lookups)} lookups · ${count(n.pings)} pings (${count(n.unanswered)} unanswered) · ${bytes(n.received)} in, ${bytes(n.sent)} out · ${count(n.requests)} relay requests${n.latency ? `, ${n.latency.toFixed(0)} ms round trip` : ''}`
      : 'No network: this machine was booted without a relay.');
    u.connections.replaceChildren(...(n?.recent ?? []).map((r) => el('tr', {},
      el('td', { textContent: r.what }),
      el('td', { textContent: r.sent || r.received ? `${r.state} · ↑${bytes(r.sent)} ↓${bytes(r.received)}` : r.state }))));

    const f = s.fetches;
    const stack = this.stackBytes;
    u.disk(t.p9Requests
      ? `${count(f.chunks)} chunks, ${bytes(f.bytes)} downloaded${stack ? ` of ${bytes(stack)} in the layer stack` : ''}; ${f.ahead ? `${count(f.ahead)} of them before they were needed` : ''}${f.ahead && f.chunks > f.ahead ? ', the others' : ''}${f.chunks > (f.ahead ?? 0) ? ` ${(f.ms / (f.chunks - (f.ahead ?? 0))).toFixed(0)} ms each` : ''} · guest waited ${count(t.p9Waits)} times · ${count(t.storeBlobs)} blobs held`
      : 'No layered filesystem activity: the guest has not mounted it yet.');
    u.streamed({ got: stack ? Math.min(f.bytes, stack) : 0, left: stack ? Math.max(0, stack - f.bytes) : 0 });
    u.recent.replaceChildren(...f.recent.map((r) => el('tr', {}, el('td', { textContent: r.digest }), el('td', { textContent: `${bytes(r.bytes)} · ${r.ms.toFixed(0)} ms` }))));
  }

  /** One hue, brighter where more of the region's pages hold data. */
  paint(canvas, cells) {
    const g = canvas.getContext?.('2d');
    if (!g) return;
    const img = g.createImageData(32, 16);
    for (let i = 0; i < 512; i++) {
      const v = cells[i] ? 0.2 + 0.8 * cells[i] : 0;
      const from = [22, 27, 34], to = [132, 185, 243];
      for (let c = 0; c < 3; c++) img.data[i * 4 + c] = from[c] + (to[c] - from[c]) * v;
      img.data[i * 4 + 3] = 255;
    }
    g.putImageData(img, 0, 0);
  }
}

customElements.define('subimago-telemetry', Telemetry);
