// <subimago-layers>: shows the layer stack, lets you browse the merged filesystem (or any one layer),
// preview files, and see what the running guest has changed. All text from layers is untrusted and is only
// ever inserted with textContent.
//
// Set from outside:  stack (bottom→top, index 0 is the base), known, changes, running, notice, fetchBlob
// Events (bubbling): layer-add {digest}, layer-remove {digest}, verify-data, refresh-changes,
//                    retry-upload, refresh-known

import { mergeStack, layerView, buildIndex, listDir, search, fmtBytes, fmtMode } from './layers.js';

const PALETTE = ['#8b949e', '#58a6ff', '#3fb950', '#d29922', '#bc8cff', '#f778ba', '#39c5cf', '#ff9b6b'];
const colorOf = (i) => PALETTE[i % PALETTE.length];
const short = (d) => d.slice(0, 12);

const CSS = `
:host { display: flex; flex-direction: column; min-height: 0; background: #161b22; color: #e6edf3; border-left: 1px solid #30363d; font: 13px/1.4 system-ui, sans-serif; }
* { box-sizing: border-box; }
nav { display: flex; border-bottom: 1px solid #30363d; }
nav button { flex: 1; background: none; color: #8b949e; border: 0; border-bottom: 2px solid transparent; padding: .5rem; font: inherit; cursor: pointer; }
nav button[aria-selected=true] { color: #e6edf3; border-color: #58a6ff; }
section { flex: 1; min-height: 0; overflow: auto; padding: .6rem; }
.card { border: 1px solid #30363d; border-left: 4px solid var(--c); border-radius: 6px; padding: .5rem .6rem; margin-bottom: .5rem; background: #0e1116; }
.card.bad { border-color: #f85149; background: #1b1113; }
.row { display: flex; gap: .4rem; align-items: center; flex-wrap: wrap; }
.grow { flex: 1; }
.mono { font: 12px ui-monospace, Menlo, Consolas, monospace; }
.dim { color: #8b949e; }
.chip { font-size: 11px; padding: 0 .4rem; border-radius: 9px; border: 1px solid #30363d; }
.ok { color: #3fb950; border-color: #238636; } .err { color: #ff7b72; border-color: #f85149; } .warn { color: #d29922; border-color: #9e6a03; }
button.b, select, input { background: #0e1116; color: #e6edf3; border: 1px solid #30363d; border-radius: 5px; padding: .2rem .5rem; font: inherit; }
button.b { cursor: pointer; } button.b:hover:not(:disabled) { border-color: #58a6ff; } button.b:disabled { opacity: .5; cursor: default; }
input { min-width: 0; }
.notice { padding: .4rem .6rem; border-radius: 6px; margin-bottom: .5rem; border: 1px solid #30363d; }
.notice.error { border-color: #f85149; color: #ff7b72; } .notice.info { color: #58a6ff; }
table { width: 100%; border-collapse: collapse; }
td { padding: .15rem .3rem; white-space: nowrap; } tr.item:hover { background: #1f242c; cursor: pointer; }
td.name { width: 100%; max-width: 0; overflow: hidden; text-overflow: ellipsis; }
.crumbs span { cursor: pointer; color: #58a6ff; } .crumbs span:hover { text-decoration: underline; }
pre { margin: .4rem 0 0; padding: .5rem; background: #0e1116; border: 1px solid #30363d; border-radius: 6px; max-height: 14rem; overflow: auto; white-space: pre-wrap; word-break: break-all; font: 12px ui-monospace, monospace; }
.dot { display: inline-block; width: .6rem; height: .6rem; border-radius: 50%; background: var(--c); margin-right: .3rem; }
.A { color: #3fb950; } .M { color: #d29922; } .D { color: #ff7b72; text-decoration: line-through; }
h4 { margin: .8rem 0 .3rem; font-size: 12px; color: #8b949e; font-weight: 600; text-transform: uppercase; letter-spacing: .04em; }
`;

function h(tag, props = {}, ...kids) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (k === 'class') el.className = v;
    else if (k === 'style') el.style.cssText = v;
    else if (k.startsWith('on')) el.addEventListener(k.slice(2), v);
    else if (v !== undefined && v !== false) el.setAttribute(k, v === true ? '' : v);
  }
  for (const kid of kids.flat(Infinity)) if (kid != null && kid !== false) el.append(kid);
  return el;
}

class LayerPanel extends HTMLElement {
  #root = this.attachShadow({ mode: 'open' });
  #tab = 'stack';
  #path = '';
  #source = 'merged'; // 'merged' or a layer index
  #query = '';
  #selected = null; // { path, ... } being previewed
  #preview = null;
  #stack = [];
  #known = [];
  #changes = null;
  #running = false;
  #notice = null;
  #merged = null; // cache: { key, map, index }
  fetchBlob = async () => { throw new Error('no fetchBlob'); };

  connectedCallback() { this.#render(); }

  set stack(v) { this.#stack = v ?? []; this.#merged = null; if (this.#source !== 'merged' && this.#source >= this.#stack.length) this.#source = 'merged'; this.#render(); }
  get stack() { return this.#stack; }
  set known(v) { this.#known = v ?? []; this.#render(); }
  set changes(v) { this.#changes = v; this.#render(); }
  set running(v) { this.#running = !!v; if (!v) this.#changes = null; this.#render(); }
  set notice(v) { this.#notice = v; this.#render(); }
  select(tab) { this.#tab = tab; this.#render(); }

  #emit(name, detail) { this.dispatchEvent(new CustomEvent(name, { detail, bubbles: true, composed: true })); }

  /** Only usable layers take part in the merged view: nothing is ever shown on top of a bad layer. */
  #view() {
    const usable = [];
    for (const l of this.#stack) { if (!l.usable || !l.parsed) break; usable.push(l); }
    const key = usable.map((l) => l.digest).join() + '|' + this.#source;
    if (this.#merged?.key !== key) {
      let map;
      if (this.#source === 'merged') {
        map = mergeStack(usable.map((l) => l.parsed));
        for (const v of map.values()) v.layer = usable[v.layer] ? this.#stack.indexOf(usable[v.layer]) : 0;
      } else {
        // One layer on its own: its diff, not the result of applying it.
        const l = this.#stack[this.#source];
        map = l?.usable && l.parsed ? layerView(l.parsed, this.#source) : new Map();
      }
      this.#merged = { key, map, index: buildIndex(map), count: usable.length };
    }
    return this.#merged;
  }

  #render() {
    if (!this.isConnected) return;
    const tabs = [['stack', 'Stack'], ['browse', 'Browse'], ['changes', 'Changes']];
    const body = { stack: () => this.#renderStack(), browse: () => this.#renderBrowse(), changes: () => this.#renderChanges() }[this.#tab]();
    this.#root.replaceChildren(
      h('style', {}, CSS),
      h('nav', { role: 'tablist' }, tabs.map(([id, label]) => h('button', { role: 'tab', 'aria-selected': this.#tab === id, onclick: () => { this.#tab = id; this.#render(); } }, label))),
      h('section', {}, this.#notice && h('div', { class: `notice ${this.#notice.kind ?? 'info'}` }, this.#notice.text, this.#notice.action && h('button', { class: 'b', style: 'margin-left:.5rem', onclick: () => this.#emit(this.#notice.action.event) }, this.#notice.action.label)), body),
    );
  }

  // ---- Stack ----

  #renderStack() {
    const inStack = new Set(this.#stack.map((l) => l.digest));
    const cards = [...this.#stack].map((l, i) => ({ l, i })).reverse().map(({ l, i }) => {
      const role = i === 0 ? 'base' : l.role === 'session' ? 'committed' : 'layer';
      return h('div', { class: `card ${l.usable ? '' : 'bad'}`, style: `--c:${colorOf(i)}` },
        h('div', { class: 'row' },
          h('b', {}, `${i}`), h('span', { class: 'chip' }, role),
          h('span', { class: `chip ${l.usable ? 'ok' : 'err'}` }, l.usable ? 'valid' : l.status),
          this.#running && h('span', { class: `chip ${l.running ? 'ok' : 'warn'}`, title: l.running ? 'part of the running guest' : 'takes effect at the next boot' }, l.running ? '● running' : 'next boot'),
          l.builtOn === false && h('span', { class: 'chip warn', title: 'built on a different stack than the layers below it (advisory)' }, '⚠ built on another stack'),
          h('span', { class: 'grow' }),
          h('button', { class: 'b', title: 'copy digest', onclick: () => navigator.clipboard?.writeText(l.digest) }, 'copy'),
          i > 0 && h('button', { class: 'b', title: 'remove from the stack (next boot)', onclick: () => this.#emit('layer-remove', { digest: l.digest }) }, '✕')),
        h('div', { class: 'mono', title: l.digest }, short(l.digest) + '…'),
        h('div', { class: 'dim' }, l.usable || l.entries ? `${l.entries} entries · ${fmtBytes(l.bytes)}` : '', l.pending ? ' · not uploaded' : ''),
        !l.usable && h('div', { class: 'err' }, l.detail || l.status),
        l.usable && h('div', { class: 'row', style: 'margin-top:.3rem' }, h('button', { class: 'b', onclick: () => { this.#source = i; this.#path = ''; this.#query = ''; this.#selected = null; this.#preview = null; this.#tab = 'browse'; this.#render(); } }, 'browse this layer')));
    });
    const candidates = this.#known.filter((k) => !inStack.has(k.digest));
    const sel = h('select', { class: 'grow' }, h('option', { value: '' }, candidates.length ? 'layers in the store…' : '(no other layers in the store)'),
      candidates.map((k) => h('option', { value: k.digest, disabled: k.corrupt }, `${short(k.digest)}  ${k.entries} entries${k.corrupt ? '  CORRUPT' : ''}`)));
    const txt = h('input', { class: 'grow mono', placeholder: 'or paste a digest', size: 10 });
    const add = (d) => { d = d.trim().toLowerCase(); if (d) this.#emit('layer-add', { digest: d }); };
    const bad = this.#stack.find((l) => !l.usable);
    return [
      bad ? h('div', { class: 'notice error' }, `Layer ${this.#stack.indexOf(bad)} (${short(bad.digest)}) is ${bad.status}. Nothing above it can be used until it is fixed or removed.`)
        : this.#stack.length ? h('div', { class: 'notice info' }, 'Every layer is intact and everything below it is valid.') : h('div', { class: 'dim' }, 'No base layer found. Run `make layer`.'),
      cards,
      h('h4', {}, 'Add a layer on top'),
      h('div', { class: 'row' }, sel, h('button', { class: 'b', onclick: () => add(sel.value) }, 'Add')),
      h('div', { class: 'row', style: 'margin-top:.4rem' }, txt, h('button', { class: 'b', onclick: () => add(txt.value) }, 'Add')),
      h('div', { class: 'row', style: 'margin-top:.6rem' },
        h('button', { class: 'b', onclick: () => this.#emit('refresh-known') }, 'Refresh list'),
        h('button', { class: 'b', title: 'Download every data chunk and check its hash', onclick: () => this.#emit('verify-data') }, 'Verify all data')),
      h('div', { class: 'dim', style: 'margin-top:.5rem' }, 'Order matters: layers apply bottom to top. Changes to the stack take effect at the next boot.'),
    ];
  }

  // ---- Browse ----

  #renderBrowse() {
    const { map, index, count } = this.#view();
    if (!count) return h('div', { class: 'dim' }, 'No usable layers to browse.');
    const src = h('select', { onchange: (e) => { this.#source = e.target.value === 'merged' ? 'merged' : +e.target.value; this.#path = ''; this.#query = ''; this.#selected = null; this.#preview = null; this.#render(); } },
      h('option', { value: 'merged', selected: this.#source === 'merged' }, 'merged stack'),
      this.#stack.map((l, i) => l.usable && h('option', { value: i, selected: this.#source === i }, `only layer ${i} (${short(l.digest)})`)));
    const q = h('input', { class: 'grow', placeholder: 'find a path…', value: this.#query, oninput: (e) => { this.#query = e.target.value; this.#renderList(listBox); } });
    const crumbs = h('div', { class: 'crumbs mono' }, h('span', { onclick: () => this.#cd('') }, '/'),
      this.#path.split('/').filter(Boolean).map((seg, i, a) => [' ', h('span', { onclick: () => this.#cd(a.slice(0, i + 1).join('/')) }, seg), '/']));
    const listBox = h('div', {});
    this.#renderList(listBox);
    return [h('div', { class: 'row', style: 'margin-bottom:.4rem' }, src, q), crumbs, listBox, this.#renderPreview()];
  }

  #cd(p) { this.#path = p; this.#query = ''; this.#selected = null; this.#preview = null; this.#render(); }

  #renderList(box) {
    const { map, index } = this.#view();
    const rows = this.#query ? search(map, this.#query) : listDir(index, map, this.#path);
    box.replaceChildren(...[rows.length ? h('table', {}, rows.map((r) => this.#row(r))) : h('div', { class: 'dim' }, this.#query ? 'no matches' : 'empty directory'),
      this.#query && rows.length >= 200 && h('div', { class: 'dim' }, 'showing the first 200 matches')].filter(Boolean));
  }

  #row(r) {
    const e = r.entry;
    const icon = e.type === 'dir' ? '📁' : e.type === 'link' ? '🔗' : e.type === 'whiteout' ? '🚫' : '📄';
    const label = this.#query ? r.path : r.name;
    return h('tr', { class: 'item', onclick: () => (e.type === 'dir' ? this.#cd(r.path) : this.#open(r)) },
      h('td', {}, icon),
      h('td', { class: `name mono ${e.type === 'whiteout' ? 'D' : ''}`, title: e.type === 'whiteout' ? `${r.path}: deleted by this layer` : e.implicit ? `${r.path}: not changed by this layer, shown so its files can be reached` : r.path }, label, e.type === 'link' && h('span', { class: 'dim' }, ` → ${e.target}`), e.type === 'whiteout' && h('span', { class: 'dim' }, ' (deleted)'), e.implicit && h('span', { class: 'dim' }, ' (context)')),
      h('td', { class: 'dim mono' }, e.type === 'file' ? fmtBytes(e.size) : ''),
      h('td', { class: 'dim mono' }, e.type === 'whiteout' ? '' : fmtMode(e.type, e.mode)),
      h('td', {}, h('span', { class: 'dot', style: `--c:${colorOf(r.layer)}`, title: `layer ${r.layer}` }), String(r.layer)));
  }

  #open(r) {
    this.#selected = r;
    this.#preview = { state: r.entry.type === 'file' && r.entry.chunks.length ? 'loading' : 'none' };
    this.#render();
    const e = r.entry;
    if (this.#preview.state !== 'loading') return;
    this.fetchBlob(e.chunks[0].digest).then((bytes) => {
      if (this.#selected !== r) return;
      this.#preview = { state: 'ready', bytes };
      this.#render();
    }).catch((err) => {
      if (this.#selected !== r) return;
      this.#preview = { state: 'error', message: String(err.message ?? err) };
      this.#render();
    });
  }

  #renderPreview() {
    const r = this.#selected;
    if (!r) return null;
    const e = r.entry;
    const head = h('div', { style: 'margin-top:.6rem' }, h('b', { class: 'mono' }, r.path),
      h('div', { class: 'dim' }, `${e.type} · ${fmtMode(e.type, e.mode)} · uid ${e.uid} gid ${e.gid} · from layer ${r.layer}`, e.type === 'file' ? ` · ${fmtBytes(e.size)} in ${e.chunks.length} chunk(s)` : ''));
    let body = null;
    if (e.type === 'link') body = h('pre', {}, `→ ${e.target}`);
    else if (e.type === 'file' && !e.chunks.length) body = h('pre', {}, '(empty file)');
    else if (this.#preview?.state === 'loading') body = h('div', { class: 'dim' }, 'fetching and verifying…');
    else if (this.#preview?.state === 'error') body = h('div', { class: 'err' }, this.#preview.message);
    else if (this.#preview?.state === 'ready') {
      const b = this.#preview.bytes;
      let text = null;
      try { text = new TextDecoder('utf-8', { fatal: true }).decode(b.subarray(0, 4096)); } catch { /* binary */ }
      body = [h('pre', {}, text ?? Array.from(b.subarray(0, 256), (x) => x.toString(16).padStart(2, '0')).join(' ') + (b.length > 256 ? ' …' : '')),
        h('div', { class: 'dim' }, text ? 'first 4 KiB' : 'binary: first 256 bytes', e.chunks.length > 1 ? ' of the first chunk' : '')];
    }
    return [head, body];
  }

  // ---- Changes ----

  #renderChanges() {
    if (!this.#running) return h('div', { class: 'dim' }, 'Boot the guest to see what it has changed since boot. This is what Commit layer would save.');
    const c = this.#changes;
    const top = h('div', { class: 'row', style: 'margin-bottom:.4rem' }, h('button', { class: 'b', onclick: () => this.#emit('refresh-changes') }, 'Refresh'),
      c && h('span', { class: 'dim' }, `${c.length} change(s)`));
    if (!c) return [top, h('div', { class: 'dim' }, 'Press Refresh.')];
    if (!c.length) return [top, h('div', { class: 'dim' }, 'Nothing changed since boot.')];
    return [top, h('table', {}, c.slice(0, 1000).map((x) => h('tr', {}, h('td', { class: `mono ${x.kind}` }, x.kind), h('td', { class: `mono name ${x.kind}`, title: x.path }, x.path), h('td', { class: 'dim mono' }, x.kind === 'D' || !x.size ? '' : fmtBytes(x.size))))),
      c.length > 1000 && h('div', { class: 'dim' }, `…and ${c.length - 1000} more`)];
  }
}

customElements.define('subimago-layers', LayerPanel);
