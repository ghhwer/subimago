// <subimago-catalog>: what the server has to offer, and managing it. Layers in the store, their files, and
// the kernels and bases.
//
// It manages the store and knows nothing about the machine being set up; only `booted`, the digests a running
// machine is reading from, matters here, because those cannot be deleted.
//
// Set from outside:  store (the store listing), unused ({blobs, bytes, recent} no layer refers to), bases, kernels, booted, notice, fetchBlob
// Events (bubbling): layer-delete {digest}, refresh-known, prune

import { parseManifest, mergeStack, layerView, buildIndex, listDir, search, fmtBytes, fmtMode, dependencyTree } from './layers.js';
import { Panel, h, nest, needs, colorOf, short } from './ui.js';

class CatalogPanel extends Panel {
  #tab = 'layers';
  #path = '';
  #source = null; // the stack being browsed: { stack: [base … layer], at: the layer looked at, merged }
  #query = '';
  #selected = null; // { path, ... } being previewed
  #preview = null;
  #store = [];
  #unused = null;
  #bases = [];
  #kernels = [];
  #booted = [];
  #loaded = new Map(); // digest -> parsed manifest, { error }, or null while it loads
  #view_ = null; // cache: { key, map, index }
  fetchBlob = async () => { throw new Error('no fetchBlob'); };

  set store(v) { this.#store = v ?? []; this.update(); }
  set unused(v) { this.#unused = v; this.update(); }
  set bases(v) { this.#bases = v ?? []; this.update(); }
  set kernels(v) { this.#kernels = v ?? []; this.update(); }
  set booted(v) { this.#booted = v ?? []; this.update(); }

  /** Look through a layer's stack: the layer and everything it was built on. */
  browse(digest) {
    const chain = this.#store.find((k) => k.digest === digest)?.chain ?? [];
    this.#tab = 'browse';
    this.#show({ stack: [...chain, digest], at: chain.length, merged: true });
  }

  #show(source) {
    this.#source = source;
    this.#path = '';
    this.#query = '';
    this.#selected = null;
    this.#preview = null;
    this.update();
  }

  #load(digest) {
    if (this.#loaded.has(digest)) return;
    this.#loaded.set(digest, null);
    this.fetchBlob(digest).then((bytes) => parseManifest(new TextDecoder().decode(bytes)))
      .catch((e) => ({ error: String(e.message ?? e) }))
      .then((m) => { this.#loaded.set(digest, m); this.update(); });
  }

  /** What is being browsed, loading what it needs: { map, index, ready, error }. */
  #view() {
    const { stack, at, merged } = this.#source;
    // Merged: the files as a machine would see them with this layer on top. Otherwise what this layer changed.
    const all = merged && stack.length > 1;
    const digests = all ? stack.slice(0, at + 1) : [stack[at]];
    for (const d of digests) this.#load(d);
    const manifests = digests.map((d) => this.#loaded.get(d));
    const error = manifests.find((m) => m?.error)?.error;
    const ready = !error && manifests.every(Boolean);
    const key = `${digests.join()}|${all}|${ready}`;
    if (this.#view_?.key !== key) {
      const map = !ready ? new Map() : all ? mergeStack(manifests) : layerView(manifests[0], at);
      this.#view_ = { key, map, index: buildIndex(map), ready, error };
    }
    return this.#view_;
  }

  header() {
    const tabs = [['layers', 'Layers'], ['images', 'Images']]; // browsing is reached from a layer
    return h('nav', { role: 'tablist' }, tabs.map(([id, label]) => h('button', { role: 'tab', 'aria-selected': String((this.#tab === 'browse' ? 'layers' : this.#tab) === id), onclick: () => { this.#tab = id; this.update(); if (id === 'layers') this.emit('refresh-known'); } }, label)));
  }

  body() { return { layers: () => this.#renderLayers(), browse: () => this.#renderBrowse(), images: () => this.#renderImages() }[this.#tab](); }

  // ---- Layers ----

  /** Every layer in the store, nested under what it was built on. */
  #renderLayers() {
    const { roots, children } = dependencyTree(this.#store);
    const card = (k) => {
      const running = this.#booted.includes(k.digest);
      const base = this.#bases.find((b) => b.digest === k.digest);
      const dependents = (children.get(k.digest) ?? []).length;
      const locked = running ? 'the running machine uses it: stop it first' : dependents ? 'other layers are built on it: delete those first' : null;
      return h('div', { class: `card store ${k.base ? 'base' : ''} ${k.corrupt ? 'bad' : ''}`, 'data-digest': k.digest, style: '--c:#30363d' },
        h('div', { class: 'row' },
          k.base && h('span', { class: 'chip lock' }, '🔒 base · protected'),
          base && h('b', {}, base.name),
          needs(k.params),
          k.corrupt && h('span', { class: 'chip err' }, 'corrupt'),
          h('span', { class: 'grow' }),
          h('button', { class: 'b', title: 'copy digest', onclick: () => navigator.clipboard?.writeText(k.digest) }, 'copy'),
          !k.corrupt && h('button', { class: 'b', title: 'look through this layer and what it was built on', onclick: () => this.browse(k.digest) }, 'browse stack'),
          !k.base && h('button', { class: 'b danger', title: locked ?? 'delete from the store, for good', disabled: !!locked, onclick: () => this.emit('layer-delete', { digest: k.digest }) }, 'delete')),
        h('div', { class: 'mono', title: k.digest }, short(k.digest) + '…'),
        h('div', { class: 'dim' }, `${k.entries} entries`, k.mtime ? ` · saved ${new Date(k.mtime * 1000).toLocaleString()}` : ''));
    };
    const bases = roots.filter((k) => k.base);
    const loose = roots.filter((k) => !k.base && !k.builtOn);
    const orphans = roots.filter((k) => !k.base && k.builtOn);
    const group = (title, list) => list.length > 0 && [h('h4', {}, title), nest(list, children, card)];
    return [
      this.#store.length ? null : h('div', { class: 'dim' }, 'No layers in the store.'),
      group('Bases and what was built on them', bases),
      group('No recorded dependency', loose),
      group('Built on something the store no longer has', orphans),
      this.#unused?.blobs > 0 && [h('h4', {}, 'Unused data'), h('div', { class: 'row' },
        h('span', { class: 'grow' }, `${this.#unused.blobs} blobs (${fmtBytes(this.#unused.bytes)}) belong to no layer, as an upload that did not finish leaves them.`),
        h('button', { class: 'b danger', id: 'prune', onclick: () => this.emit('prune') }, 'Clean up'))],
      this.#unused?.recent > 0 && h('div', { class: 'dim', style: 'margin-top:.4rem' }, `${this.#unused.recent} more are too recent to judge: their layer may still be uploading.`),
      h('div', { class: 'row', style: 'margin-top:.6rem' }, h('button', { class: 'b', onclick: () => this.emit('refresh-known') }, 'Refresh list')),
    ];
  }

  // ---- Images ----

  #renderImages() {
    return [
      h('h4', {}, 'Kernels'),
      this.#kernels.length ? this.#kernels.map((k) => h('div', { class: 'card', style: '--c:#30363d' }, h('b', { class: 'mono' }, k.name), h('div', { class: 'dim' }, fmtBytes(k.bytes))))
        : h('div', { class: 'dim' }, 'No kernel. Run `make linux`.'),
      h('h4', {}, 'Base layers'),
      this.#bases.length ? this.#bases.map((b) => h('div', { class: 'card base', style: '--c:#1f6feb' }, h('b', {}, b.name), h('div', { class: 'mono', title: b.digest }, short(b.digest) + '…')))
        : h('div', { class: 'dim' }, 'No base layer. Run `make layer`.'),
      h('div', { class: 'dim', style: 'margin-top:.5rem' }, 'These are built on the server.'),
    ];
  }

  // ---- Browse ----

  #renderBrowse() {
    const { ready, error } = this.#view();
    const source = this.#source;
    const { stack, at, merged } = source;
    const name = (d) => this.#bases.find((b) => b.digest === d)?.name ?? 'layer';
    const top = this.#store.find((k) => k.digest === stack.at(-1));
    const bar = h('div', { class: 'row', style: 'margin-bottom:.6rem' },
      h('button', { class: 'b', onclick: () => { this.#tab = 'layers'; this.update(); } }, '← Layers'),
      h('label', { for: 'level' }, 'Layer'),
      h('select', { id: 'level', class: 'grow', onchange: (e) => this.#show({ ...source, at: +e.target.value }) },
        stack.map((d, i) => h('option', { value: i, selected: i === at }, `${i} · ${name(d)} (${short(d)})`))),
      h('label', { title: 'on: the files as they are with this layer on top. off: only what this layer changed' },
        h('input', { type: 'checkbox', id: 'merged', checked: merged && stack.length > 1, disabled: stack.length === 1, onchange: (e) => this.#show({ ...source, merged: e.target.checked }) }), ' merged'));
    const note = stack.length === 1 && top && !top.base && h('div', { class: 'dim', style: 'margin-bottom:.4rem' },
      top.builtOn ? 'What it was built on is not in the store, so only its own changes can be shown.' : 'It records nothing it was built on, so only its own changes are shown.');
    if (!ready) return [bar, note, h('div', { class: error ? 'err' : 'dim' }, error ?? 'Loading…')];
    const q = h('input', { class: 'grow', placeholder: 'find a path…', value: this.#query, oninput: (e) => { this.#query = e.target.value; this.#renderList(listBox); } });
    const crumbs = h('div', { class: 'crumbs mono' }, h('span', { onclick: () => this.#cd('') }, '/'),
      this.#path.split('/').filter(Boolean).map((seg, i, a) => [' ', h('span', { onclick: () => this.#cd(a.slice(0, i + 1).join('/')) }, seg), '/']));
    const listBox = h('div', {});
    this.#renderList(listBox);
    return [bar, note, h('div', { class: 'row', style: 'margin-bottom:.4rem' }, q), crumbs, listBox, this.#renderPreview()];
  }

  #cd(p) { this.#path = p; this.#query = ''; this.#selected = null; this.#preview = null; this.update(); }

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
    this.update();
    const e = r.entry;
    if (this.#preview.state !== 'loading') return;
    this.fetchBlob(e.chunks[0].digest).then((bytes) => {
      if (this.#selected !== r) return;
      this.#preview = { state: 'ready', bytes };
      this.update();
    }).catch((err) => {
      if (this.#selected !== r) return;
      this.#preview = { state: 'error', message: String(err.message ?? err) };
      this.update();
    });
  }

  #renderPreview() {
    const r = this.#selected;
    if (!r) return null;
    const e = r.entry;
    const head = h('div', { style: 'margin-top:.6rem' }, h('b', { class: 'mono' }, r.path),
      h('div', { class: 'dim' }, `${e.template ? 'template, shown with its placeholders' : e.type} · ${fmtMode(e.type, e.mode)} · uid ${e.uid} gid ${e.gid} · from layer ${r.layer}`, e.type === 'file' ? ` · ${fmtBytes(e.size)} in ${e.chunks.length} chunk(s)` : ''));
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
}

customElements.define('subimago-catalog', CatalogPanel);
