// <subimago-builder>: make a layer out of files, without a machine. What a layer needs a machine for (installing
// packages, say) is done by booting one and committing.
//
// Set from outside:  store (the store listing), bases, suggested (digest to build on), busy, notice
// Events (bubbling): layer-create {on, items} (see buildLayer in layers.js)

import { fmtBytes, placeholders } from './layers.js';
import { Panel, h, short } from './ui.js';

const enc = new TextEncoder();
const EDITABLE = 256 * 1024; // larger files are kept, but not shown in the text box
const ICON = { file: '📄', dir: '📁', link: '🔗', delete: '🚫' };
const NAME = { file: 'File', dir: 'Folder', link: 'Link', delete: 'Delete' };

/** The text of a file that can be edited as text, or null. */
function asText(bytes) {
  if (bytes.length > EDITABLE) return null;
  try {
    const text = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(bytes);
    return text.includes('\0') || text.includes('\r') ? null : text; // a text box would change the line ends
  } catch { return null; }
}

class BuilderPanel extends Panel {
  #store = [];
  #bases = [];
  #on = null;
  #items = [];
  #open = null; // the item being edited
  #dest = '/root';
  #busy = false;

  set store(v) { this.#store = v ?? []; this.update(); }
  set bases(v) { this.#bases = v ?? []; this.update(); }
  /** What to build on, unless a layer has been started already. */
  set suggested(d) { if (!this.#items.length && d) this.#on = d; this.update(); }
  set busy(v) { this.#busy = v; this.update(); }

  /** The layer was saved: start over, on top of it. */
  done(digest) { this.#items = []; this.#open = null; this.#on = digest; this.update(); }

  /** What can be built on: bases, and layers whose own stack is known. */
  #states() {
    const known = new Map(this.#store.map((k) => [k.digest, k]));
    return this.#store.filter((k) => !k.corrupt && (k.base || k.chain) && (k.chain ?? []).every((d) => known.has(d) && !known.get(d).corrupt));
  }

  #add(item) {
    const it = { mode: item.kind === 'dir' ? '755' : '644', path: '', bytes: new Uint8Array(0), target: '', template: false, ...item };
    this.#items.push(it);
    return it;
  }

  #new(kind) { this.#open = this.#add({ kind, path: '/' }); this.update(); }

  /** A file with placeholders is a template unless the person says otherwise. Returns what is wrong with it, if anything. */
  #detect(it) {
    try { it.template = placeholders(it.bytes).length > 0; return null; } catch (e) { it.template = true; return e.message; }
  }

  async #upload(files) {
    for (const f of files) {
      const path = `${this.#dest.replace(/\/+$/, '')}/${f.webkitRelativePath || f.name}`;
      const it = this.#add({ kind: 'file', path, bytes: new Uint8Array(await f.arrayBuffer()) });
      this.#detect(it);
      if (it.bytes[0] === 0x23 && it.bytes[1] === 0x21) it.mode = '755'; // "#!": a script
    }
    this.update();
  }

  body() {
    const states = this.#states();
    if (!states.some((k) => k.digest === this.#on)) this.#on = states.find((k) => k.base)?.digest ?? states[0]?.digest ?? null;
    const name = (k) => this.#bases.find((b) => b.digest === k.digest)?.name ?? `layer ${short(k.digest)}, saved ${new Date(k.mtime * 1000).toLocaleString()}`;
    const upload = (label, dir) => h('label', { class: 'dim' }, `${label} `, h('input', { type: 'file', multiple: true, webkitdirectory: dir, onchange: (e) => this.#upload([...e.target.files]) }));
    return [
      h('div', { class: 'dim', style: 'margin-bottom:.6rem' }, 'Make a layer from files. To install software instead, boot a machine, do it there and press “Commit layer”.'),
      h('div', { class: 'row' }, h('label', { for: 'on' }, 'Build on'),
        h('select', { id: 'on', class: 'grow', onchange: (e) => { this.#on = e.target.value; } }, states.map((k) => h('option', { value: k.digest, selected: k.digest === this.#on }, `${'· '.repeat(k.chain?.length ?? 0)}${name(k)}`)))),
      h('h4', {}, 'What the layer changes'),
      this.#items.length ? this.#items.map((it) => this.#row(it)) : h('div', { class: 'dim' }, 'Nothing yet. Add a file.'),
      h('div', { class: 'row', style: 'margin-top:.6rem' }, Object.keys(ICON).map((kind) => h('button', { class: 'b', 'data-new': kind, onclick: () => this.#new(kind) }, `${ICON[kind]} ${NAME[kind]}`))),
      h('div', { class: 'row', style: 'margin-top:.6rem' },
        h('label', {}, 'Upload into ', h('input', { class: 'mono', value: this.#dest, oninput: (e) => { this.#dest = e.target.value; } })),
        upload('files', false), upload('a folder', true)),
      h('div', { class: 'dim', style: 'margin:.8rem 0' }, 'A file can leave out a key: write ', h('span', { class: 'mono' }, '{{subimago:API_KEY}}'), ' in its place. Whoever boots the layer is asked for API_KEY; the server never gets it. Do not put the key itself in a layer: anyone who can read the store can read it.'),
      h('button', { class: 'b', id: 'create', disabled: this.#busy || !this.#items.length || !this.#on, onclick: () => this.emit('layer-create', { on: this.#on, items: this.#items.map((it) => ({ ...it })) }) }, this.#busy ? 'Saving…' : 'Create layer'),
    ];
  }

  #row(it) {
    const open = this.#open === it;
    const label = h('b', { class: 'mono grow' }, it.path);
    const tag = h('span', {});
    const info = () => {
      let names = [], bad = null;
      if (it.kind === 'file' && it.template) try { names = placeholders(it.bytes); } catch (e) { bad = e.message; }
      tag.replaceChildren(...[it.kind === 'file' && h('span', { class: 'dim' }, `${fmtBytes(it.bytes.length)} `), names.length > 0 && h('span', { class: 'chip warn' }, `asks for ${names.join(', ')}`), bad && h('span', { class: 'chip err' }, bad)].filter(Boolean));
    };
    info();
    return h('div', { class: 'card item', style: `--c:${open ? '#58a6ff' : '#30363d'}` },
      h('div', { class: 'row' }, ICON[it.kind], label, tag,
        h('button', { class: 'b', onclick: () => { this.#open = open ? null : it; this.update(); } }, open ? 'close' : 'edit'),
        h('button', { class: 'b danger', onclick: () => { this.#items = this.#items.filter((x) => x !== it); if (open) this.#open = null; this.update(); } }, 'remove')),
      open && this.#editor(it, label, info));
  }

  // Typing changes the item and the few things that show it, not the whole panel, so the cursor stays put.
  #editor(it, label, info) {
    const field = (name, key, props = {}) => h('label', { class: 'dim' }, `${name} `, h('input', { class: 'mono', 'data-field': key, value: it[key], ...props, oninput: (e) => { it[key] = e.target.value; label.textContent = it.path; } }));
    const parts = [field('path', 'path', { style: 'width:22rem', placeholder: '/etc/app.conf' })];
    if (it.kind === 'file' || it.kind === 'dir') parts.push(field('mode', 'mode', { style: 'width:4rem', title: 'octal: 644 a file, 600 private, 755 a program or folder' }));
    if (it.kind === 'link') parts.push(field('points to', 'target', { style: 'width:22rem' }));
    if (it.kind !== 'file') return h('div', { class: 'row', style: 'margin-top:.5rem' }, parts);
    const fill = h('input', { type: 'checkbox', 'data-field': 'template', onchange: (e) => { it.template = e.target.checked; info(); } });
    fill.checked = it.template;
    parts.push(h('label', { class: 'dim', title: 'replace {{subimago:NAME}} with the value given at boot' }, fill, ' fill in at boot'));
    const text = asText(it.bytes);
    const box = text === null ? h('div', { class: 'dim', style: 'margin-top:.4rem' }, 'Uploaded as it is: not text that can be edited here.')
      : h('textarea', { class: 'mono', rows: 10, spellcheck: 'false', style: 'width:100%;margin-top:.4rem;resize:vertical', oninput: (e) => {
        it.bytes = enc.encode(e.target.value);
        this.#detect(it);
        fill.checked = it.template;
        info();
      } });
    if (text !== null) box.value = text;
    return [h('div', { class: 'row', style: 'margin-top:.5rem' }, parts), box];
  }
}

customElements.define('subimago-builder', BuilderPanel);
