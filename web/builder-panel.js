// <subimago-builder>: make a layer out of files, commands to run, or both.
//
// Set from outside:  store (the store listing), bases, suggested (digest to build on), busy, notice,
//                    progress ({done, total} bytes uploaded)
// Call: log(line) for what the commands print, done(digest) when it is saved
// Events (bubbling): layer-create {on, name, items, commands, cores, ramMib, spaceMib} (see buildLayer in layers.js, parseCommands in recipe.js),
//                    layer-cancel

import { fmtBytes, placeholders } from '../sdk/index.js';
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
  #commands = '';
  #name = '';
  #machine = { cores: '1', ramMib: '512', spaceMib: '1024' };
  // Kept from one render to the next, so output does not re-render the panel and the scroll position stays.
  #log = h('pre', { id: 'log', role: 'log', hidden: true, style: 'max-height:20rem' });
  #lines = [];
  #progress = h('div', { id: 'progress', hidden: true, style: 'margin-top:.6rem' });

  set store(v) { this.#store = v ?? []; this.update(); }
  set bases(v) { this.#bases = v ?? []; this.update(); }
  /** What to build on, unless a layer has been started already. */
  set suggested(d) { if (!this.#items.length && !this.#commands && !this.#busy && d) this.#on = d; this.update(); }
  set busy(v) { this.#busy = v; if (v) { this.#lines = []; this.#log.hidden = true; } else this.#progress.hidden = true; this.update(); }
  set progress({ done, total }) {
    this.#progress.hidden = false;
    this.#progress.replaceChildren(h('progress', { value: done, max: total || 1, style: 'width:100%' }), h('div', { class: 'dim' }, `Uploading: ${fmtBytes(done)} of ${fmtBytes(total)}`));
  }

  log(line) {
    const el = this.#log;
    const follow = el.hidden || el.scrollTop + el.clientHeight >= el.scrollHeight - 20;
    el.hidden = false;
    this.#lines.push(line);
    if (this.#lines.length > 2000) this.#lines.splice(0, 500);
    el.textContent = this.#lines.join('\n');
    if (follow) el.scrollTop = el.scrollHeight;
  }

  /** The layer was saved: start over, on top of it. */
  done(digest) { this.#items = []; this.#commands = ''; this.#name = ''; this.#open = null; this.#on = digest; this.update(); }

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
    const name = (k) => this.#bases.find((b) => b.digest === k.digest)?.name ?? `${k.names?.length ? k.names.join(', ') : 'layer'} ${short(k.digest)}, saved ${new Date(k.mtime * 1000).toLocaleString()}`;
    const upload = (label, dir) => h('label', { class: 'dim' }, `${label} `, h('input', { type: 'file', multiple: true, webkitdirectory: dir, onchange: (e) => this.#upload([...e.target.files]) }));
    const create = h('button', { class: 'b', id: 'create', onclick: () => this.emit('layer-create', { on: this.#on, name: this.#name.trim(), items: this.#items.map((it) => ({ ...it })), commands: this.#commands, ...Object.fromEntries(Object.entries(this.#machine).map(([k, v]) => [k, +v])) }) }, this.#busy ? 'Building…' : 'Create layer');
    const ready = () => { create.disabled = this.#busy || !this.#on || !(this.#items.length || this.#commands.trim()); };
    ready();
    const commands = h('textarea', { id: 'commands', class: 'mono', rows: 4, spellcheck: 'false', placeholder: 'RUN apk add --no-cache python3', style: 'width:100%;margin-top:.4rem;resize:vertical', oninput: (e) => { this.#commands = e.target.value; ready(); } });
    commands.value = this.#commands;
    const pick = (label, key, title, choices) => h('label', { class: 'dim', title }, `${label} `, h('select', { id: key, onchange: (e) => { this.#machine[key] = e.target.value; } },
      choices.map(([value, text]) => h('option', { value, selected: value === this.#machine[key] }, text))));
    const size = (...mib) => mib.map((n) => [String(n), n < 1024 ? `${n} MiB` : `${n / 1024} GiB`]);
    return [
      h('div', { class: 'dim', style: 'margin-bottom:.6rem' }, 'Make a layer from files, commands, or both.'),
      h('div', { class: 'row' }, h('label', { for: 'on' }, 'Build on'),
        h('select', { id: 'on', class: 'grow', onchange: (e) => { this.#on = e.target.value; } }, states.map((k) => h('option', { value: k.digest, selected: k.digest === this.#on }, `${'· '.repeat(k.chain?.length ?? 0)}${name(k)}`)))),
      h('h4', {}, 'Files'),
      this.#items.length ? this.#items.map((it) => this.#row(it)) : h('div', { class: 'dim' }, 'None.'),
      h('div', { class: 'row', style: 'margin-top:.6rem' }, Object.keys(ICON).map((kind) => h('button', { class: 'b', 'data-new': kind, onclick: () => this.#new(kind) }, `${ICON[kind]} ${NAME[kind]}`))),
      h('div', { class: 'row', style: 'margin-top:.6rem' },
        h('label', {}, 'Upload into ', h('input', { class: 'mono', value: this.#dest, oninput: (e) => { this.#dest = e.target.value; } })),
        upload('files', false), upload('a folder', true)),
      h('div', { class: 'dim', style: 'margin:.8rem 0' }, 'A file can leave out a key: write ', h('span', { class: 'mono' }, '{{subimago:API_KEY}}'), ' in its place. Whoever boots the layer is asked for API_KEY; the server never gets it. Do not put the key itself in a layer: anyone who can read the store can read it.'),
      h('h4', {}, 'Commands'),
      h('div', { class: 'dim' }, 'Run in a machine of their own after the files are in place, one per line, each in a new shell; the first that fails stops it. Installing packages needs a relay (Machine, Boot options). A file that asks for a key is added afterwards, so commands do not see it.'),
      commands,
      h('div', { class: 'row', style: 'margin-top:.6rem' }, 
        h('label', { class: 'dim', title: 'what to call the layer, here and on the command line; it can be given one later' }, 'Name ', h('input', { id: 'name', class: 'mono', value: this.#name, placeholder: 'optional', autocomplete: 'off', spellcheck: 'false', oninput: (e) => { this.#name = e.target.value; } })),
        pick('Cores', 'cores', 'for commands that do several things at once, such as make -j; one program with one thread is no faster', ['1', '2', '4', '8'].map((n) => [n, n])),
        pick('Memory', 'ramMib', 'what the commands can use', size(512, 1024)),
        pick('Disk', 'spaceMib', 'how much the commands can write, whether or not it stays', size(256, 512, 1024)), create,
        this.#busy && h('button', { class: 'b danger', id: 'cancel', onclick: () => this.emit('layer-cancel') }, 'Cancel')),
      this.#progress,
      this.#log,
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
