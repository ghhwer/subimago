// <subimago-releases>: what the server offers to boot, and which of it this browser keeps.
//
// Set from outside:  releases ([{ name, versions, dev }] or null while unknown), chosen ('acme/python@0.1.0'), kept (from
//                    keptReleases()), keeping ({ done, total } while one is downloaded), notice
// Events (bubbling): release-use {which}, release-keep {which}, release-drop {name, version}, keep-cancel, refresh-releases

import { Panel, h, fmtBytes } from './ui.js';

/** `acme/python@dev` and all its versions, as the server has them: the first is what to take if nobody chose. */
export const all = (releases) => (releases ?? []).flatMap((r) => [...r.versions, ...(r.dev ? ['dev'] : [])].map((v) => `${r.name}@${v}`));

class ReleasesPanel extends Panel {
  #releases = null;
  #chosen = null;
  #kept = [];
  #keeping = null;

  set releases(v) { this.#releases = v; this.update(); }
  set chosen(v) { this.#chosen = v; this.update(); }
  set kept(v) { this.#kept = v ?? []; this.update(); }
  set keeping(v) { this.#keeping = v; this.update(); }

  body() {
    const list = this.#releases, top = h('div', { class: 'row' }, h('h4', { class: 'grow' }, 'Releases on the server'), h('button', { class: 'b', onclick: () => this.emit('refresh-releases') }, 'Refresh'));
    if (!list) return [top, h('div', { class: 'dim' }, 'Asking the server…')];
    if (!list.length) return [top, h('div', { class: 'dim' }, 'None yet. A project sends one with `subimago push`.'), this.#gone([])];
    return [top, list.map((r) => this.#card(r)), this.#gone(all(list))];
  }

  #card(r) {
    const which = all([r]), chosen = which.includes(this.#chosen);
    const picked = chosen ? this.#chosen : which[0];
    const version = h('select', { 'aria-label': `version of ${r.name}`, onchange: () => this.emit('release-use', { which: version.value }) },
      which.map((w) => h('option', { value: w, selected: w === picked }, w === `${r.name}@dev` ? 'dev (unfinished)' : w.split('@')[1])));
    return h('div', { class: `card ${chosen ? 'current' : ''}`, 'data-release': r.name, style: '--c:#58a6ff' },
      h('div', { class: 'row' }, h('b', { class: 'mono grow' }, r.name), version,
        chosen ? h('span', { class: 'chip ok' }, 'selected') : h('button', { class: 'b', onclick: () => this.emit('release-use', { which: picked }) }, 'select'),
        this.#keep(picked)));
  }

  /** Whether this browser has it, and the button that changes that. */
  #keep(which) {
    const copy = this.#kept.find((k) => `${k.name}@${k.version}` === which);
    if (copy?.complete) return [h('span', { class: 'chip', title: 'boots without downloading anything' }, `in this browser, ${fmtBytes(copy.bytes)}`), h('button', { class: 'b', onclick: () => this.emit('release-drop', copy) }, 'remove')];
    if (this.#keeping?.which === which) return [h('span', { class: 'dim' }, `${fmtBytes(this.#keeping.done)} of ${fmtBytes(this.#keeping.total)}`), h('button', { class: 'b', onclick: () => this.emit('keep-cancel') }, 'cancel')];
    return h('button', { class: 'b', disabled: !!this.#keeping, title: 'download all of it now, so that it boots without waiting', onclick: () => this.emit('release-keep', { which }) }, copy ? 'keep the rest' : 'keep');
  }

  /** Copies of what the server does not have any more. */
  #gone(offered) {
    const old = this.#kept.filter((k) => !offered.includes(`${k.name}@${k.version}`));
    return old.length > 0 && [h('h4', {}, 'Only in this browser'), old.map((k) => h('div', { class: 'card', style: '--c:#30363d' }, h('div', { class: 'row' }, h('b', { class: 'mono grow' }, `${k.name}@${k.version}`), h('span', { class: 'dim' }, fmtBytes(k.bytes)), h('button', { class: 'b', onclick: () => this.emit('release-drop', k) }, 'remove'))))];
  }
}

customElements.define('subimago-releases', ReleasesPanel);
